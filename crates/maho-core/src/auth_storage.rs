//! Port of senpi packages/coding-agent/src/core/auth-storage.ts (the storage layer).
//!
//! Credentials are kept as serde_json values so an auth.json read and rewritten keeps every field
//! and key order; typed accessors expose the api_key/oauth shapes senpi validates on load.
//!
//! AuthStorage also drives OAuth login and logout through maho-ai's OAuth providers and
//! dynamically registered extension OAuth providers.

use std::collections::HashMap;
use std::path::Path;
use std::sync::Arc;

use serde_json::{Map, Value};

use maho_ai::auth::types::{
    AccountLoginOrigin, AccountLoginReceipt, AuthEvent, AuthInteraction, AuthPrompt,
    AuthPromptKind, Credential, OAuthAuth, OAuthCredential, ProviderAuthInteraction,
};
use maho_ai::compat::extension_oauth_types::{
    OAuthAuthInfo, OAuthDeviceCodeInfo, OAuthLoginCallbacks, OAuthPrompt, OAuthSelectOption,
    OAuthSelectPrompt,
};
use maho_ai::utils::abort::{AbortController, AbortSignal};

use maho_support::read_text;

use crate::auth_store_load_error::AuthStoreLoadError;
use crate::config::get_agent_dir;
use crate::lockfile_policy::{
    CredentialStoreBusyError, FILE_STORAGE_LOCK_RETRY_BUDGET_MS, FILE_STORAGE_SYNC_LOCK_BUDGET_MS,
    acquire_lock_async, acquire_lock_sync,
};
use crate::paths::{content_revision, get_file_content_revision, normalize_path};
use crate::resolve_config_value::{is_command_config_value, resolve_config_value};
use crate::text::strip_bom;

pub type AuthStorageData = Map<String, Value>;

pub const AUTH_FILE_MODE: u32 = 0o600;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CredentialKind {
    ApiKey,
    Oauth,
}

pub fn credential_kind(credential: &Value) -> Option<CredentialKind> {
    match credential.get("type").and_then(Value::as_str) {
        Some("api_key") => Some(CredentialKind::ApiKey),
        Some("oauth") => Some(CredentialKind::Oauth),
        _ => None,
    }
}

/// The typed pool view of a stored credential, for the shared pi-ai pool kind helpers.
fn pooled_credential(credential: &Value) -> Option<maho_ai::auth::pool::slots::PooledCredential> {
    serde_json::from_value(credential.clone()).ok()
}

/// A signed-out OAuth registration stays stored for re-login but is not a credential the provider
/// has (senpi#6884).
pub fn is_signed_out_registration(credential: &Value) -> bool {
    let pooled = pooled_credential(credential);
    maho_ai::auth::pool::slots::is_signed_out_registration(pooled.as_ref())
}

fn from_pool_kind(kind: maho_ai::auth::pool::kinds::CredentialKind) -> CredentialKind {
    match kind {
        maho_ai::auth::pool::kinds::CredentialKind::OAuth => CredentialKind::Oauth,
        maho_ai::auth::pool::kinds::CredentialKind::ApiKey => CredentialKind::ApiKey,
    }
}

fn kind_label(kind: CredentialKind) -> &'static str {
    match kind {
        CredentialKind::Oauth => "OAuth login",
        CredentialKind::ApiKey => "API key",
    }
}

/// A credential problem the user should see once per change: `id` changes when the problem does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AuthNotice {
    pub id: String,
    pub provider: String,
    pub message: String,
}

/// One notice per provider whose stored credential holds slots its type cannot use (senpi#3448).
/// Nothing is changed: which credential pays stays the user's choice.
pub fn unused_login_notices(data: &AuthStorageData) -> Vec<crate::auth_notices::AuthNoticeSource> {
    let mut notices = Vec::new();
    for (provider, credential) in data {
        let Some(in_use_kind) = credential_kind(credential) else {
            continue;
        };
        let Some(pooled) = pooled_credential(credential) else {
            continue;
        };
        for pool_kind in maho_ai::auth::pool::kinds::unused_slot_kinds(Some(&pooled)) {
            let kind = from_pool_kind(pool_kind);
            let slots: Vec<maho_ai::auth::pool::slots::CredentialSlot> =
                maho_ai::auth::pool::slots::list_slots(Some(&pooled))
                    .into_iter()
                    .filter(|slot| maho_ai::auth::pool::kinds::slot_kind(slot) == Some(pool_kind))
                    .collect();
            let names: Vec<String> = slots.iter().map(|slot| slot.name.clone()).collect();
            let in_use = kind_label(in_use_kind);
            notices.push(crate::auth_notices::AuthNoticeSource {
                base_id: format!("{provider}:{}:{}", if kind == CredentialKind::Oauth { "oauth" } else { "api_key" }, names.join(",")),
                material: serde_json::to_string(&slots).ok(),
                provider: provider.clone(),
                message: format!(
                    "{provider}: an {} saved earlier is stored next to your {in_use} but is never used; the {in_use} stays in use. It is still in auth.json ({}); to switch to it, save it again with /login (the {in_use} is backed up first).",
                    kind_label(kind),
                    names.join(", "),
                ),
            });
        }
    }
    notices
}

/// What a login that replaced a credential of the other kind tells the user (senpi#3448, #3486).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CredentialReplacement {
    pub replaced: CredentialKind,
    pub backup_path: Option<String>,
}

pub fn describe_credential_replacement(
    provider: &str,
    replacement: &CredentialReplacement,
) -> String {
    let location = match &replacement.backup_path {
        Some(path) => format!(" It is saved in {path}"),
        None => " It was not backed up".to_owned(),
    };
    format!(
        "Your {} for {provider} was replaced by this login.{location}; to switch back, log in with it again.",
        kind_label(replacement.replaced)
    )
}

pub fn credential_key(credential: &Value) -> Option<&str> {
    credential.get("key").and_then(Value::as_str)
}

pub fn credential_env(credential: &Value) -> Option<HashMap<String, String>> {
    let env = credential.get("env")?.as_object()?;
    let mut out = HashMap::new();
    for (key, value) in env {
        out.insert(key.clone(), value.as_str()?.to_owned());
    }
    Some(out)
}

/// senpi `validateReadOnlyAuthData`: the read-only store refuses an unknown type or a malformed credential.
/// The mutable store reads with `parse_auth_document` instead (auth_store_load_error.rs).
fn validate_credential(provider_id: &str, credential: &Value) -> Result<(), String> {
    let Some(object) = credential.as_object() else {
        return Err(format!(
            "Invalid auth.json credential for provider \"{provider_id}\""
        ));
    };
    // A key object must be exactly a reference shape (senpi#3858 `assertCredentialReferences`).
    crate::auth_credential_values::assert_credential_references(provider_id, credential)
        .map_err(|error| error.to_string())?;
    match object.get("type").and_then(Value::as_str) {
        Some("api_key") => {
            let key_ok = crate::auth_credential_values::is_valid_stored_key(object.get("key"));
            let env_ok = match object.get("env") {
                None => true,
                Some(Value::Object(env)) => env.values().all(Value::is_string),
                Some(_) => false,
            };
            if key_ok && env_ok {
                Ok(())
            } else {
                Err(format!(
                    "Invalid auth.json credential for provider \"{provider_id}\""
                ))
            }
        }
        Some("oauth") => {
            let access_ok = object.get("access").map(Value::is_string).unwrap_or(false);
            let refresh_ok = object.get("refresh").map(Value::is_string).unwrap_or(false);
            let expires_ok = object
                .get("expires")
                .and_then(Value::as_f64)
                .map(f64::is_finite)
                .unwrap_or(false);
            if access_ok && refresh_ok && expires_ok {
                Ok(())
            } else {
                Err(format!(
                    "Invalid auth.json credential for provider \"{provider_id}\""
                ))
            }
        }
        _ => Err(format!(
            "Invalid auth.json credential for provider \"{provider_id}\""
        )),
    }
}

pub fn parse_auth_json(content: &str) -> Result<AuthStorageData, String> {
    let parsed: Value = serde_json::from_str(strip_bom(content))
        .map_err(|error| format!("Failed to read auth.json: {error}"))?;
    let Some(object) = parsed.as_object() else {
        return Err("Invalid auth.json: expected an object".to_owned());
    };
    for (provider_id, credential) in object {
        validate_credential(provider_id, credential)?;
    }
    Ok(object.clone())
}

/// Heals pools poisoned by a build that stored a provider-owned pool's flat sentinel as a generated
/// login-N slot: such a slot resolves to sentinel material and hard-errors every request that picks it.
pub fn repair_poisoned_pool_slots(data: &AuthStorageData) -> (AuthStorageData, bool) {
    let mut repaired: Option<AuthStorageData> = None;
    for (provider_id, credential) in data {
        if !credential.is_object() {
            continue;
        }
        if let Some(healed) = repair_managed_sentinel_slots(provider_id, credential) {
            let target = repaired.get_or_insert_with(|| data.clone());
            target.insert(provider_id.clone(), healed);
        }
    }
    match repaired {
        Some(repaired) => (repaired, true),
        None => (data.clone(), false),
    }
}

/// A slot carrying the provider's `<providerId>-managed` sentinel as both access and refresh can
/// never authenticate; drop it and clear a pin that named it (senpi `repairManagedSentinelSlots`).
/// The raw JSON object is filtered in place so every other byte of the credential survives.
fn repair_managed_sentinel_slots(provider_id: &str, credential: &Value) -> Option<Value> {
    let object = credential.as_object()?;
    let accounts = object.get("accounts")?.as_array()?;
    let kept: Vec<Value> = accounts
        .iter()
        .filter(|account| {
            !serde_json::from_value::<maho_ai::auth::pool::slots::CredentialSlot>(
                (*account).clone(),
            )
            .is_ok_and(|slot| {
                maho_ai::auth::pool::slots::is_managed_sentinel_slot(provider_id, &slot)
            })
        })
        .cloned()
        .collect();
    if kept.len() == accounts.len() {
        return None;
    }
    let mut updated = object.clone();
    if let Some(pinned) = object.get("pinned").and_then(Value::as_str)
        && !kept
            .iter()
            .any(|slot| slot.get("name").and_then(Value::as_str) == Some(pinned))
    {
        updated.remove("pinned");
    }
    updated.insert("accounts".to_owned(), Value::Array(kept));
    Some(Value::Object(updated))
}

/// A write stages a fresh 0o600 file and renames it over the store, so the credential file is never
/// briefly world-readable and never half-written; a wider mode of an existing file is kept, and a
/// symlink stays a link to the replaced file. On Windows the staging file is created with a
/// protected owner-only DACL, so there is no exposure window either.
// SAFETY-DIVERGENCE(senpi packages/coding-agent/src/core/auth-storage.ts): upstream chmods 0o600 and
// has no Windows ACL handling; mhc creates auth.json with a protected owner-only DACL on Windows.
#[cfg(not(windows))]
pub fn write_auth_file(path: &str, content: &str) -> Result<(), String> {
    maho_support::replace_private_file(Path::new(path), content.as_bytes())
        .map_err(|error| rename_failure_message(&error, false))
}

#[cfg(windows)]
pub fn write_auth_file(path: &str, content: &str) -> Result<(), String> {
    let target =
        maho_support::resolve_replace_target(Path::new(path)).map_err(|error| error.to_string())?;
    let temporary = maho_support::unique_temp_path(&target);
    let written =
        owner_acl::create_owner_only_file(&temporary.to_string_lossy(), content.as_bytes())
            .and_then(|()| {
                maho_support::rename_over(&temporary, &target)
                    .map_err(|error| rename_failure_message(&error, true))
            });
    if written.is_err() {
        let _ = std::fs::remove_file(&temporary);
    }
    written
}

/// The document at `path`, or `None` when there is no file. Every other failure is an error: a store
/// taken for a missing one would be replaced by the next write, with every credential in it.
fn read_auth_file(path: &str) -> Result<Option<String>, String> {
    match read_text(Path::new(path)) {
        Ok(content) => Ok(Some(content)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(AuthStoreLoadError::unreadable(error).message()),
    }
}

/// On Windows a rename onto a file another process holds open fails with access denied or a
/// sharing/lock violation. Say that the file may be in use and that nothing was saved, and keep
/// the original error (with its OS code) at the end instead of a bare `rename` failure
/// (senpi#6860). Any other failure keeps its own text.
fn rename_failure_message(error: &std::io::Error, windows: bool) -> String {
    let held_open = windows
        && (error.kind() == std::io::ErrorKind::PermissionDenied
            || matches!(error.raw_os_error(), Some(5 | 32 | 33)));
    if !held_open {
        return error.to_string();
    }
    format!(
        "Could not replace auth.json: it may be in use, so this change was not saved. Retry after closing the file; if the error persists, check write permissions. {error}"
    )
}

/// Unix applies `mode` best-effort. Windows ignores the mode bits and always makes a file
/// owner-only (protected DACL, current user SID, full control); directories are left alone.
fn set_mode(path: &str, mode: u32) -> Result<(), String> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode));
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = mode;
        if Path::new(path).is_dir() {
            return Ok(());
        }
        owner_acl::restrict_to_owner(path)
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = (path, mode);
        Ok(())
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod owner_acl {
    //! Owner-only DACL for auth.json on Windows: one allow ACE for the current user SID, with
    //! inheritance blocked (protected DACL), mirroring Unix 0600.
    // SAFETY (module-wide): every `unsafe` block is one Win32 call (or a read of its out-parameters)
    // whose pointers come from live local buffers that outlive the call.

    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Security::Authorization::{SE_FILE_OBJECT, SetNamedSecurityInfoW};
    use windows_sys::Win32::Security::{
        ACL, AddAccessAllowedAce, DACL_SECURITY_INFORMATION, GetLengthSid, GetTokenInformation,
        InitializeAcl, InitializeSecurityDescriptor, PROTECTED_DACL_SECURITY_INFORMATION,
        SECURITY_ATTRIBUTES, SetSecurityDescriptorControl, SetSecurityDescriptorDacl, TOKEN_QUERY,
        TOKEN_USER, TokenUser,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateFileW, FILE_ALL_ACCESS, FILE_ATTRIBUTE_NORMAL,
    };
    use windows_sys::Win32::System::Threading::{GetCurrentProcess, OpenProcessToken};

    const ACL_REVISION: u32 = 2;
    const SECURITY_DESCRIPTOR_REVISION: u32 = 1;
    const SE_DACL_PROTECTED: u16 = 0x1000;
    const GENERIC_WRITE: u32 = 0x4000_0000;

    /// The current user's SID, kept inside the TOKEN_USER buffer that owns it.
    pub(super) struct UserSid {
        buffer: Vec<u64>,
    }

    impl UserSid {
        pub(super) fn current() -> Result<Self, String> {
            let mut token: HANDLE = null_mut();
            // SAFETY: GetCurrentProcess is a pseudo-handle; `token` is a valid out-pointer.
            if unsafe { OpenProcessToken(GetCurrentProcess(), TOKEN_QUERY, &mut token) } == 0 {
                return Err(last_error("OpenProcessToken"));
            }
            let result = Self::from_token(token);
            // SAFETY: `token` was opened above and is closed exactly once.
            unsafe { CloseHandle(token) };
            result
        }

        fn from_token(token: HANDLE) -> Result<Self, String> {
            let mut length = 0u32;
            // SAFETY: a null buffer with length 0 asks only for the required size.
            unsafe { GetTokenInformation(token, TokenUser, null_mut(), 0, &mut length) };
            if length == 0 {
                return Err(last_error("GetTokenInformation(size)"));
            }
            let mut buffer = vec![0u64; (length as usize).div_ceil(8)];
            // SAFETY: `buffer` holds at least `length` bytes and is 8-byte aligned.
            let ok = unsafe {
                GetTokenInformation(
                    token,
                    TokenUser,
                    buffer.as_mut_ptr().cast::<c_void>(),
                    length,
                    &mut length,
                )
            };
            if ok == 0 {
                return Err(last_error("GetTokenInformation"));
            }
            Ok(Self { buffer })
        }

        pub(super) fn sid(&self) -> *mut c_void {
            // SAFETY: the buffer was filled with a TOKEN_USER by GetTokenInformation.
            unsafe { (*self.buffer.as_ptr().cast::<TOKEN_USER>()).User.Sid }
        }
    }

    /// An ACL with one full-control allow ACE for the user, plus a protected descriptor holding it.
    struct OwnerDescriptor {
        _sid: UserSid,
        acl: Vec<u32>,
        descriptor: Vec<u64>,
    }

    impl OwnerDescriptor {
        fn new() -> Result<Self, String> {
            let sid = UserSid::current()?;
            let mut acl = vec![0u32; 64];
            let mut descriptor = vec![0u64; 8];
            let acl_ptr = acl.as_mut_ptr().cast::<ACL>();
            let descriptor_ptr = descriptor.as_mut_ptr().cast::<c_void>();
            // SAFETY: `acl` (256 bytes) fits one ACE for any SID (max 68 bytes); `descriptor`
            // (64 bytes) exceeds SECURITY_DESCRIPTOR_MIN_LENGTH; `sid` is valid for the whole block.
            let ok = unsafe {
                GetLengthSid(sid.sid()) as usize <= 68
                    && InitializeAcl(acl_ptr, 256, ACL_REVISION) != 0
                    && AddAccessAllowedAce(acl_ptr, ACL_REVISION, FILE_ALL_ACCESS, sid.sid()) != 0
                    && InitializeSecurityDescriptor(descriptor_ptr, SECURITY_DESCRIPTOR_REVISION)
                        != 0
                    && SetSecurityDescriptorDacl(descriptor_ptr, 1, acl_ptr, 0) != 0
                    && SetSecurityDescriptorControl(
                        descriptor_ptr,
                        SE_DACL_PROTECTED,
                        SE_DACL_PROTECTED,
                    ) != 0
            };
            if !ok {
                return Err(last_error("building the owner-only security descriptor"));
            }
            Ok(Self {
                _sid: sid,
                acl,
                descriptor,
            })
        }
    }

    fn last_error(call: &str) -> String {
        // SAFETY: GetLastError has no preconditions.
        format!("{call} failed with Win32 error {}", unsafe {
            GetLastError()
        })
    }

    fn wide(path: &str) -> Vec<u16> {
        std::ffi::OsStr::new(path)
            .encode_wide()
            .chain(std::iter::once(0))
            .collect()
    }

    /// Creates `path` (must not exist) with the owner-only descriptor applied at creation, then
    /// writes `content`; no byte lands in a file with a wider ACL.
    pub(super) fn create_owner_only_file(path: &str, content: &[u8]) -> Result<(), String> {
        use std::io::Write;
        let _ = std::fs::remove_file(path);
        let owner = OwnerDescriptor::new()?;
        let attributes = SECURITY_ATTRIBUTES {
            nLength: std::mem::size_of::<SECURITY_ATTRIBUTES>() as u32,
            lpSecurityDescriptor: owner.descriptor.as_ptr().cast_mut().cast::<c_void>(),
            bInheritHandle: 0,
        };
        let name = wide(path);
        // SAFETY: `name` is NUL-terminated; `attributes` and its descriptor outlive the call.
        let handle = unsafe {
            CreateFileW(
                name.as_ptr(),
                GENERIC_WRITE,
                0,
                &attributes,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                null_mut(),
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(last_error("CreateFileW"));
        }
        // SAFETY: `handle` is a freshly created, valid, exclusively owned file handle.
        let mut file = unsafe { std::fs::File::from_raw_handle(handle) };
        file.write_all(content)
            .and_then(|()| maho_support::atomic::tolerate_refusal(file.sync_all()))
            .map_err(|error| error.to_string())
    }

    /// Replaces the DACL of `path` with the protected owner-only one.
    pub(super) fn restrict_to_owner(path: &str) -> Result<(), String> {
        let owner = OwnerDescriptor::new()?;
        let name = wide(path);
        // SAFETY: `name` is NUL-terminated; the ACL buffer is a valid initialized ACL.
        let status = unsafe {
            SetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION | PROTECTED_DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                owner.acl.as_ptr().cast::<ACL>(),
                null(),
            )
        };
        if status != 0 {
            return Err(format!(
                "SetNamedSecurityInfoW failed with Win32 error {status}"
            ));
        }
        Ok(())
    }

    /// Test helper: `(ace_count, first_ace_is_current_user)` of the file's DACL.
    #[cfg(test)]
    pub(super) fn dacl_summary(path: &str) -> (u32, bool) {
        use windows_sys::Win32::Foundation::LocalFree;
        use windows_sys::Win32::Security::Authorization::GetNamedSecurityInfoW;
        use windows_sys::Win32::Security::{
            ACCESS_ALLOWED_ACE, ACL_SIZE_INFORMATION, AclSizeInformation, EqualSid, GetAce,
            GetAclInformation,
        };
        let user = UserSid::current().expect("current user sid");
        let name = wide(path);
        let mut acl: *mut ACL = null_mut();
        let mut descriptor: *mut c_void = null_mut();
        // SAFETY: out-pointers are valid locals; `descriptor` is freed below after the last use of `acl`.
        let status = unsafe {
            GetNamedSecurityInfoW(
                name.as_ptr(),
                SE_FILE_OBJECT,
                DACL_SECURITY_INFORMATION,
                null_mut(),
                null_mut(),
                &mut acl,
                null_mut(),
                &mut descriptor,
            )
        };
        assert_eq!(status, 0, "GetNamedSecurityInfoW");
        let mut info = ACL_SIZE_INFORMATION {
            AceCount: 0,
            AclBytesInUse: 0,
            AclBytesFree: 0,
        };
        // SAFETY: `acl` is a valid ACL returned above; `info` is the matching out-structure.
        let ok = unsafe {
            GetAclInformation(
                acl,
                (&mut info as *mut ACL_SIZE_INFORMATION).cast::<c_void>(),
                std::mem::size_of::<ACL_SIZE_INFORMATION>() as u32,
                AclSizeInformation,
            )
        };
        assert_ne!(ok, 0, "GetAclInformation");
        let mut first_is_user = false;
        if info.AceCount > 0 {
            let mut ace: *mut c_void = null_mut();
            // SAFETY: index 0 < AceCount; `ace` points into `acl`, and SidStart begins the ACE's SID.
            unsafe {
                assert_ne!(GetAce(acl, 0, &mut ace), 0, "GetAce");
                let sid = std::ptr::addr_of_mut!((*ace.cast::<ACCESS_ALLOWED_ACE>()).SidStart);
                first_is_user = EqualSid(sid.cast::<c_void>(), user.sid()) != 0;
            }
        }
        // SAFETY: `descriptor` was allocated by GetNamedSecurityInfoW and is freed once.
        unsafe { LocalFree(descriptor) };
        (info.AceCount, first_is_user)
    }
}

pub struct FileAuthStorageBackend {
    auth_path: String,
}

impl FileAuthStorageBackend {
    pub fn new(auth_path: &str) -> Self {
        Self {
            auth_path: normalize_path(auth_path, &crate::paths::PathInputOptions::default()),
        }
    }

    pub fn auth_path(&self) -> &str {
        &self.auth_path
    }

    fn ensure_parent_dir(&self) -> Result<(), String> {
        if let Some(parent) = Path::new(&self.auth_path).parent()
            && !parent.exists()
        {
            std::fs::create_dir_all(parent).map_err(|error| error.to_string())?;
            set_mode(&parent.to_string_lossy(), 0o700)?;
        }
        Ok(())
    }

    /// senpi#7815: a store linked from another agent dir is never written. A write would replace the link with a copy
    /// of another account's sign-in; the refusal names the store as `linked_signin`.
    fn refuse_linked_write(&self) -> Result<(), String> {
        if crate::linked_sign_in::is_linked_sign_in_store(&self.auth_path) {
            return Err(crate::linked_sign_in::LinkedSignInError::new(&self.auth_path).to_string());
        }
        Ok(())
    }

    /// Only under the lock: the empty store must not land on one that another process just wrote.
    fn ensure_file_exists(&self) -> Result<(), String> {
        // A linked store, even a dangling link, is the owner's: nothing is created in its place.
        if crate::linked_sign_in::is_linked_sign_in_store(&self.auth_path) {
            return Ok(());
        }
        let exists = Path::new(&self.auth_path)
            .try_exists()
            .map_err(|error| AuthStoreLoadError::unreadable(error).message())?;
        if !exists {
            write_auth_file(&self.auth_path, "{}")?;
        } else {
            // An auth.json that predates owner-only handling (or was loosened) is tightened on open.
            #[cfg(windows)]
            set_mode(&self.auth_path, AUTH_FILE_MODE)?;
        }
        Ok(())
    }

    pub fn with_lock<T>(
        &self,
        action: impl FnOnce(Option<&str>) -> Result<(T, Option<String>), String>,
    ) -> Result<T, String> {
        self.ensure_parent_dir()?;
        let mut guard = acquire_lock_sync(&self.auth_path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS)
            .map_err(|error: CredentialStoreBusyError| error.message())?;
        self.ensure_file_exists()?;
        let current = read_auth_file(&self.auth_path)?;
        let (result, next) = action(current.as_deref())?;
        guard.assert_held()?;
        if next.is_some() {
            self.refuse_linked_write()?;
        }
        if let Some(next) = next
            && !guard.broker_write(&next)?
        {
            write_auth_file(&self.auth_path, &next)?;
        }
        Ok(result)
    }

    pub async fn with_lock_async<T>(
        &self,
        action: impl AsyncFnOnce(Option<&str>) -> Result<(T, Option<String>), String>,
    ) -> Result<T, String> {
        self.ensure_parent_dir()?;
        let mut guard = acquire_lock_async(&self.auth_path, FILE_STORAGE_LOCK_RETRY_BUDGET_MS)
            .await
            .map_err(|error: CredentialStoreBusyError| error.message())?;
        self.ensure_file_exists()?;
        let current = read_auth_file(&self.auth_path)?;
        let (result, next) = action(current.as_deref()).await?;
        guard.assert_held()?;
        if let Some(next) = next {
            self.refuse_linked_write()?;
            let path = self.auth_path.clone();
            tokio::task::spawn_blocking(move || {
                if !guard.broker_write(&next)? {
                    write_auth_file(&path, &next)?;
                }
                Ok::<(), String>(())
            })
            .await
            .map_err(|error| error.to_string())??;
        }
        Ok(result)
    }
}

#[derive(Default)]
pub struct InMemoryAuthStorageBackend {
    value: std::sync::Mutex<Option<String>>,
}

impl InMemoryAuthStorageBackend {
    pub fn with_lock<T>(
        &self,
        action: impl FnOnce(Option<&str>) -> Result<(T, Option<String>), String>,
    ) -> Result<T, String> {
        let mut guard = self.value.lock().expect("in-memory auth lock");
        let (result, next) = action(guard.as_deref())?;
        if let Some(next) = next {
            *guard = Some(next);
        }
        Ok(result)
    }

    pub fn content(&self) -> Option<String> {
        self.value.lock().expect("in-memory auth lock").clone()
    }
}

/// One-off synchronous read of a stored credential, without resolving configured key values.
pub fn read_stored_credential(provider_id: &str, auth_path: &str) -> Option<Value> {
    let content = read_auth_file(&normalize_path(
        auth_path,
        &crate::paths::PathInputOptions::default(),
    ))
    .ok()??;
    let data = crate::auth_store_load_error::parse_auth_document(&content).ok()?;
    read_by_provider_id(&data, provider_id)
}

/// Reads a record keyed by provider id, preferring the canonical key over legacy spellings.
pub fn read_by_provider_id(data: &AuthStorageData, provider_id: &str) -> Option<Value> {
    let canonical = maho_ai::legacy_provider_ids::normalize_provider_id(provider_id);
    if let Some(credential) = data.get(&canonical) {
        return Some(credential.clone());
    }
    for legacy in maho_ai::legacy_provider_ids::legacy_provider_ids_for(&canonical) {
        if let Some(credential) = data.get(legacy) {
            return Some(credential.clone());
        }
    }
    None
}

/// Every stored spelling of a provider id: the canonical key and the legacy ids that normalize to
/// it. Reads already fall back to the legacy spelling (senpi#1989); removal reaches it too, so a
/// readable credential can never survive removal (senpi#6644).
fn provider_key_spellings(provider_id: &str) -> Vec<String> {
    let canonical = maho_ai::legacy_provider_ids::normalize_provider_id(provider_id);
    let mut keys = vec![canonical.clone()];
    keys.extend(
        maho_ai::legacy_provider_ids::legacy_provider_ids_for(&canonical)
            .into_iter()
            .map(str::to_owned),
    );
    keys
}

/// The key a provider's credential is stored under: canonical first, then legacy spellings
/// (senpi `storedProviderKey`).
fn stored_provider_key(data: &AuthStorageData, provider_id: &str) -> Option<String> {
    provider_key_spellings(provider_id)
        .into_iter()
        .find(|key| data.contains_key(key))
}

/// Removes every stored spelling of a provider, so a legacy copy can neither survive a sign-out
/// nor reappear once the canonical entry is gone (senpi#6644).
fn remove_provider_keys(data: &mut AuthStorageData, provider_id: &str) {
    for key in provider_key_spellings(provider_id) {
        data.remove(&key);
    }
}

/// Clears session secrets without discarding the registration's non-secret metadata: what a
/// sign-out leaves behind (senpi `clearTokens`).
fn clear_tokens(credential: &mut Map<String, Value>) {
    credential.insert("access".to_owned(), Value::String(String::new()));
    credential.insert("refresh".to_owned(), Value::String(String::new()));
    credential.insert("expires".to_owned(), Value::from(0.0));
    credential.remove("idToken");
    credential.remove("key");
    credential.insert("signedOut".to_owned(), Value::Bool(true));
}

/// The pooled accounts a write signed out: signed out in `next` and not signed out before it.
fn newly_signed_out_accounts(current: Option<&Value>, next: &Value) -> Vec<String> {
    if next.get("type").and_then(Value::as_str) != Some("oauth") {
        return Vec::new();
    }
    // An account the write removed entirely ended its sign-in too, like the slot-health side
    // (senpi#6644): its shadow copy must lose the token as well.
    let next_names: Vec<&str> = next
        .get("accounts")
        .and_then(Value::as_array)
        .map(|accounts| {
            accounts
                .iter()
                .filter_map(|account| account.get("name").and_then(Value::as_str))
                .collect()
        })
        .unwrap_or_default();
    let mut ended: Vec<String> = current
        .filter(|current| current.get("type").and_then(Value::as_str) == Some("oauth"))
        .and_then(|current| current.get("accounts"))
        .and_then(Value::as_array)
        .map(|accounts| {
            accounts
                .iter()
                .filter_map(|account| account.get("name").and_then(Value::as_str))
                .filter(|name| !next_names.contains(name))
                .map(str::to_owned)
                .collect()
        })
        .unwrap_or_default();
    let Some(accounts) = next.get("accounts").and_then(Value::as_array) else {
        let mut seen = Vec::new();
        for name in ended {
            if !seen.contains(&name) {
                seen.push(name);
            }
        }
        return seen;
    };
    let signed_out_before = |name: &str| {
        current
            .filter(|current| current.get("type").and_then(Value::as_str) == Some("oauth"))
            .and_then(|current| current.get("accounts"))
            .and_then(Value::as_array)
            .is_some_and(|accounts| {
                accounts.iter().any(|account| {
                    account.get("name").and_then(Value::as_str) == Some(name)
                        && account.get("signedOut").and_then(Value::as_bool) == Some(true)
                })
            })
    };
    for account in accounts {
        let Some(name) = account.get("name").and_then(Value::as_str) else {
            continue;
        };
        let signed_out = account.get("signedOut").and_then(Value::as_bool) == Some(true);
        if signed_out && !signed_out_before(name) && !ended.iter().any(|ended| ended == name) {
            ended.push(name.to_owned());
        }
    }
    ended
}

/// A shadowed duplicate after a sign-out: an OAuth registration keeps its non-secret metadata signed
/// out (every account after a full sign-out, the named ones after a one-account sign-out), while a
/// non-OAuth duplicate is dropped. `accounts` is None for a full sign-out.
fn signed_out_duplicate(credential: &Value, accounts: Option<&[String]>) -> Option<Value> {
    let Some(object) = credential.as_object() else {
        return accounts.map(|_| credential.clone());
    };
    if object.get("type").and_then(Value::as_str) != Some("oauth") {
        return accounts.map(|_| credential.clone());
    }
    let mut next = object.clone();
    if accounts.is_none() {
        clear_tokens(&mut next);
    }
    if let Some(entries) = next.get_mut("accounts").and_then(Value::as_array_mut) {
        for entry in entries {
            let Some(account) = entry.as_object_mut() else {
                continue;
            };
            let name = account.get("name").and_then(Value::as_str);
            let selected = accounts.is_none()
                || accounts.is_some_and(|accounts| {
                    accounts
                        .iter()
                        .any(|signed_out| Some(signed_out.as_str()) == name)
                });
            if selected {
                clear_tokens(account);
            }
        }
    }
    Some(Value::Object(next))
}

/// A sign-out also signs out a shadowed duplicate under another spelling, so no live session token
/// stays on disk behind it: all of it after a full sign-out, the same accounts after a one-account
/// sign-out (senpi#6644).
fn clear_shadowed_provider_keys(
    data: &mut AuthStorageData,
    provider_id: &str,
    key: &str,
    current: Option<&Value>,
    next: &Value,
) {
    let accounts = if is_signed_out_registration(next) {
        None
    } else {
        let signed_out = newly_signed_out_accounts(current, next);
        if signed_out.is_empty() {
            return;
        }
        Some(signed_out)
    };
    for spelling in provider_key_spellings(provider_id) {
        if spelling == key {
            continue;
        }
        let Some(shadow) = data.get(&spelling).cloned() else {
            continue;
        };
        match signed_out_duplicate(&shadow, accounts.as_deref()) {
            Some(cleared) => {
                data.insert(spelling, cleared);
            }
            None => {
                data.remove(&spelling);
            }
        }
    }
}

pub fn serialize_auth_data(data: &AuthStorageData) -> String {
    let mut serialized = serde_json::to_string_pretty(&Value::Object(data.clone()))
        .unwrap_or_else(|_| "{}".to_owned());
    serialized.push('\n');
    serialized
}

pub const READ_ONLY_ERROR: &str = "Read-only credential storage cannot modify auth.json";

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct OAuthProviderInfo {
    pub id: String,
    pub name: String,
}

struct LegacyInteraction {
    callbacks: Arc<dyn OAuthLoginCallbacks>,
    signal: AbortSignal,
}

#[async_trait::async_trait]
impl AuthInteraction for LegacyInteraction {
    fn signal(&self) -> Option<AbortSignal> {
        Some(self.signal.clone())
    }

    async fn prompt(&self, prompt: AuthPrompt) -> anyhow::Result<String> {
        match prompt.kind {
            AuthPromptKind::ManualCode {
                message,
                placeholder,
            } => {
                if let Some(fut) = self.callbacks.on_manual_code_input() {
                    Ok(fut.await)
                } else {
                    Ok(self
                        .callbacks
                        .on_prompt(OAuthPrompt {
                            message,
                            placeholder,
                            allow_empty: None,
                            signal: prompt.signal,
                        })
                        .await)
                }
            }
            AuthPromptKind::Select { message, options } => {
                let select_options = options
                    .into_iter()
                    .map(|opt| OAuthSelectOption {
                        id: opt.id,
                        label: opt.label,
                        description: opt.description,
                    })
                    .collect();
                let value = self
                    .callbacks
                    .on_select(OAuthSelectPrompt {
                        message,
                        options: select_options,
                        signal: prompt.signal,
                    })
                    .await;
                match value {
                    Some(v) => Ok(v),
                    None => Err(anyhow::anyhow!("Login cancelled")),
                }
            }
            AuthPromptKind::Text {
                message,
                placeholder,
            }
            | AuthPromptKind::Secret {
                message,
                placeholder,
            } => Ok(self
                .callbacks
                .on_prompt(OAuthPrompt {
                    message,
                    placeholder,
                    allow_empty: None,
                    signal: prompt.signal,
                })
                .await),
        }
    }

    fn notify(&self, event: AuthEvent) {
        match event {
            AuthEvent::AuthUrl { url, instructions } => {
                self.callbacks.on_auth(OAuthAuthInfo { url, instructions });
            }
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                interval_seconds,
                expires_in_seconds,
            } => {
                self.callbacks.on_device_code(OAuthDeviceCodeInfo {
                    user_code,
                    verification_uri,
                    interval_seconds: interval_seconds.map(|v| v as u64),
                    expires_in_seconds: expires_in_seconds.map(|v| v as u64),
                });
            }
            AuthEvent::Info { message, .. } | AuthEvent::Progress { message } => {
                self.callbacks.on_progress(&message);
            }
        }
    }
}

pub struct ReadOnlyAuthStorage {
    auth_path: String,
    data: AuthStorageData,
}

impl ReadOnlyAuthStorage {
    pub fn new(auth_path: &str) -> Result<Self, String> {
        let auth_path = normalize_path(auth_path, &crate::paths::PathInputOptions::default());
        let content = read_text(Path::new(&auth_path))
            .map_err(|error| format!("Failed to read auth.json: {error}"))?;
        let data = parse_auth_json(&content)?;
        let (data, _) = repair_poisoned_pool_slots(&data);
        Ok(Self { auth_path, data })
    }

    pub fn auth_path(&self) -> &str {
        &self.auth_path
    }

    pub fn data(&self) -> &AuthStorageData {
        &self.data
    }

    pub async fn read(&self, provider_id: &str) -> Result<Option<Value>, String> {
        let Some(credential) = read_by_provider_id(&self.data, provider_id) else {
            return Ok(None);
        };
        // senpi `resolveReadOnlyCredential`: references resolve against this auth.json (senpi#3858).
        let has_reference = credential
            .get("key")
            .is_some_and(maho_ai::utils::config_reference::is_config_reference);
        if has_reference {
            return crate::auth_credential_values::resolve_read_only_credential(
                credential,
                provider_id,
                &self.auth_path,
            )
            .await
            .map(Some)
            .map_err(|error| error.to_string());
        }
        let Some(key) = credential_key(&credential) else {
            return Ok(Some(credential));
        };
        if credential_kind(&credential) != Some(CredentialKind::ApiKey)
            || !is_command_config_value(key)
        {
            return Ok(Some(credential));
        }
        let env = credential_env(&credential);
        let resolved = resolve_config_value(key, env.as_ref()).await;
        let mut credential = credential;
        if let Some(resolved) = resolved {
            credential["key"] = Value::from(resolved);
        }
        Ok(Some(credential))
    }

    /// senpi `ReadOnlyAuthStorage.readSlot`: only the selected slot's reference resolves.
    pub async fn read_slot(
        &self,
        provider_id: &str,
        slot_name: &str,
    ) -> Result<Option<maho_ai::auth::types::Credential>, String> {
        let credential = read_by_provider_id(&self.data, provider_id);
        let auth_path = self.auth_path.clone();
        let provider = provider_id.to_owned();
        crate::auth_credential_values::resolve_stored_slot(
            credential,
            provider_id,
            slot_name,
            Some(&self.auth_path),
            |flat| async move {
                crate::auth_credential_values::resolve_read_only_credential(
                    flat, &provider, &auth_path,
                )
                .await
            },
        )
        .await
        .map_err(|error| error.to_string())
    }

    /// senpi `ReadOnlyAuthStorage.readForStatus`: inspect the loaded credential with a status reader.
    pub async fn read_for_status(
        &self,
        provider_id: &str,
        read_file: &crate::config_reference_file::ConfigReferenceFileReader,
    ) -> Result<
        Option<crate::auth_credential_values::StoredStatusCredential>,
        crate::config_reference_file::ConfigReferenceReadError,
    > {
        let credential = read_by_provider_id(&self.data, provider_id);
        crate::auth_credential_values::inspect_stored_credential(
            credential.as_ref(),
            provider_id,
            Some(&self.auth_path),
            read_file,
        )
        .await
    }

    pub fn list(&self) -> Vec<(String, CredentialKind)> {
        self.data
            .iter()
            .filter(|(_, credential)| !is_signed_out_registration(credential))
            .filter_map(|(provider_id, credential)| {
                credential_kind(credential).map(|kind| (provider_id.clone(), kind))
            })
            .collect()
    }

    pub fn modify(&self) -> Result<(), String> {
        Err(READ_ONLY_ERROR.to_owned())
    }

    pub fn delete(&self) -> Result<(), String> {
        Err(READ_ONLY_ERROR.to_owned())
    }
}

type RefreshLocks = std::sync::Mutex<HashMap<(String, String), Arc<tokio::sync::Mutex<()>>>>;

/// What the in-memory snapshot was last loaded from (senpi#6511). `Unloaded` also stands for a
/// failed load, so the next reader tries again; `Loaded(None)` is a store loaded with no auth.json
/// present, which is a settled state rather than a reason to reload every time.
#[derive(Clone, Debug, PartialEq, Eq)]
enum ReadRevision {
    Unloaded,
    Loaded(Option<String>),
}

pub struct AuthStorage {
    storage: AuthStorageBackend,
    auth_path: Option<String>,
    data: std::sync::Mutex<AuthStorageData>,
    runtime_overrides: std::sync::Mutex<HashMap<String, String>>,
    extension_oauth_providers: std::sync::Mutex<HashMap<String, Arc<dyn OAuthAuth>>>,
    errors: std::sync::Mutex<Vec<String>>,
    notices: std::sync::Mutex<Vec<crate::auth_notices::AuthNoticeSource>>,
    seen_notices: crate::auth_notices::SeenCredentialNotices,
    taken_notices: std::sync::Mutex<std::collections::HashSet<String>>,
    replacements: std::sync::Mutex<HashMap<String, CredentialReplacement>>,
    /// The auth.json content revision the in-memory snapshot was last read from (senpi#6511).
    read_revision: std::sync::Mutex<ReadRevision>,
    /// Serializes loads so `data` and `read_revision` move together, and an older load can never
    /// overwrite a newer snapshot after a newer revision was recorded.
    load_lock: std::sync::Mutex<()>,
    pub(crate) account_mutation: tokio::sync::Mutex<()>,
    refresh_locks: RefreshLocks,
}

enum AuthStorageBackend {
    File(FileAuthStorageBackend),
    InMemory(InMemoryAuthStorageBackend),
}

impl AuthStorage {
    pub fn create(auth_path: &str) -> Self {
        let normalized = normalize_path(auth_path, &crate::paths::PathInputOptions::default());
        let storage = Self {
            storage: AuthStorageBackend::File(FileAuthStorageBackend::new(&normalized)),
            seen_notices: crate::auth_notices::SeenCredentialNotices::new(Some(
                Path::new(&normalized)
                    .parent()
                    .unwrap_or_else(|| Path::new(""))
                    .join("auth-notices-seen.json"),
            )),
            auth_path: Some(normalized),
            data: std::sync::Mutex::new(AuthStorageData::new()),
            runtime_overrides: std::sync::Mutex::new(HashMap::new()),
            extension_oauth_providers: std::sync::Mutex::new(HashMap::new()),
            errors: std::sync::Mutex::new(Vec::new()),
            notices: std::sync::Mutex::new(Vec::new()),
            taken_notices: std::sync::Mutex::new(std::collections::HashSet::new()),
            replacements: std::sync::Mutex::new(HashMap::new()),
            read_revision: std::sync::Mutex::new(ReadRevision::Unloaded),
            load_lock: std::sync::Mutex::new(()),
            account_mutation: tokio::sync::Mutex::new(()),
            refresh_locks: std::sync::Mutex::new(HashMap::new()),
        };
        storage.reload();
        storage
    }

    pub fn prepare_facts_auth_file(auth_path: &str) -> Result<(), String> {
        let backend = FileAuthStorageBackend::new(auth_path);
        backend.ensure_parent_dir()?;
        let _guard = acquire_lock_sync(&backend.auth_path, FILE_STORAGE_SYNC_LOCK_BUDGET_MS)
            .map_err(|error: CredentialStoreBusyError| error.message())?;
        backend.ensure_file_exists()
    }

    pub fn create_default() -> Self {
        Self::create(
            &Path::new(&get_agent_dir())
                .join("auth.json")
                .to_string_lossy(),
        )
    }

    pub fn in_memory(data: AuthStorageData) -> Self {
        let backend = InMemoryAuthStorageBackend::default();
        let _ = backend.with_lock(|_| Ok(((), Some(serialize_auth_data(&data)))));
        let storage = Self {
            storage: AuthStorageBackend::InMemory(backend),
            seen_notices: crate::auth_notices::SeenCredentialNotices::new(None),
            auth_path: None,
            data: std::sync::Mutex::new(AuthStorageData::new()),
            runtime_overrides: std::sync::Mutex::new(HashMap::new()),
            extension_oauth_providers: std::sync::Mutex::new(HashMap::new()),
            errors: std::sync::Mutex::new(Vec::new()),
            notices: std::sync::Mutex::new(Vec::new()),
            taken_notices: std::sync::Mutex::new(std::collections::HashSet::new()),
            replacements: std::sync::Mutex::new(HashMap::new()),
            read_revision: std::sync::Mutex::new(ReadRevision::Unloaded),
            load_lock: std::sync::Mutex::new(()),
            account_mutation: tokio::sync::Mutex::new(()),
            refresh_locks: std::sync::Mutex::new(HashMap::new()),
        };
        storage.reload();
        storage
    }

    pub fn storage_path(&self) -> Option<&str> {
        self.auth_path.as_deref()
    }

    /// Whether the store is a link to another agent dir's sign-in (senpi#7815): writes, token exchanges and
    /// sign-outs are refused, reads are unaffected.
    pub fn is_linked_sign_in_store(&self) -> bool {
        self.auth_path
            .as_deref()
            .is_some_and(crate::linked_sign_in::is_linked_sign_in_store)
    }

    /// The owner names of a linked store (senpi#7968): `None` for an owned or dangling store.
    pub fn linked_sign_in_owner(&self) -> Option<crate::linked_sign_in::LinkedSignInOwner> {
        self.auth_path
            .as_deref()
            .and_then(crate::linked_sign_in::linked_sign_in_owner)
    }

    pub(crate) fn refresh_lock(
        &self,
        provider_id: &str,
        slot_name: &str,
    ) -> Arc<tokio::sync::Mutex<()>> {
        self.refresh_locks
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .entry((provider_id.to_owned(), slot_name.to_owned()))
            .or_insert_with(|| Arc::new(tokio::sync::Mutex::new(())))
            .clone()
    }

    pub fn errors(&self) -> Vec<String> {
        self.errors
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Take every recorded load/refresh error, leaving none behind (senpi `drainErrors`).
    pub fn drain_errors(&self) -> Vec<String> {
        std::mem::take(
            &mut *self
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
        )
    }

    fn lock_set<T>(mutex: &std::sync::Mutex<T>) -> std::sync::MutexGuard<'_, T> {
        mutex
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    fn record_notice_error(&self, message: String) {
        Self::lock_set(&self.errors).push(message);
    }

    fn notice_sources(&self) -> Vec<crate::auth_notices::AuthNoticeSource> {
        Self::lock_set(&self.notices).clone()
    }

    /// Credential notices not yet marked seen; a changed problem gets a new id and shows again.
    pub fn pending_notices(&self) -> Vec<AuthNotice> {
        let sources = self.notice_sources();
        self.seen_notices
            .pending(&sources, &|message| self.record_notice_error(message))
    }

    /// Hands out each pending notice once per process (senpi#3486). With `persist_seen` the notices are
    /// also recorded as seen; a run nobody reads (RPC) leaves them pending.
    pub fn take_pending_notices(&self, persist_seen: bool) -> Vec<AuthNotice> {
        let pending = self.pending_notices();
        let pending_ids: Vec<String> = pending.iter().map(|notice| notice.id.clone()).collect();
        let taken: Vec<AuthNotice> = {
            let mut already = Self::lock_set(&self.taken_notices);
            pending
                .into_iter()
                .filter(|notice| already.insert(notice.id.clone()))
                .collect()
        };
        if persist_seen {
            // A notice an earlier non-persisting call already handed out is still pending on disk: this run
            // shows it too, so it is recorded here rather than skipped with the once-per-process filter.
            self.mark_notices_seen(&pending_ids);
        }
        taken
    }

    /// Records notices as shown, so the next launch stays quiet until the problem changes, and drops ids
    /// of problems that no longer exist even when nothing new is marked (senpi#3499). A failed write never
    /// aborts startup: it is recorded as an error and the notice may be shown once more.
    pub fn mark_notices_seen(&self, ids: &[String]) {
        let sources = self.notice_sources();
        self.seen_notices
            .mark(&sources, ids, &|message| self.record_notice_error(message));
    }

    /// The last replacement a login made for this provider, once; the caller shows it to the user.
    pub fn take_replacement(&self, provider: &str) -> Option<CredentialReplacement> {
        Self::lock_set(&self.replacements).remove(provider)
    }

    /// A login of the other kind replaces the provider's credential: back the previous bytes up first
    /// and remember the replacement for `take_replacement`. Loading never switches which credential bills.
    fn note_replacement(
        &self,
        provider: &str,
        previous: Option<&Value>,
        next: &Value,
        content: Option<&str>,
    ) -> Option<CredentialReplacement> {
        let previous_kind = credential_kind(previous?)?;
        if credential_kind(next) == Some(previous_kind) {
            return None;
        }
        let replacement = CredentialReplacement {
            replaced: previous_kind,
            backup_path: backup_auth_file(self.auth_path.as_deref(), content),
        };
        Self::lock_set(&self.replacements).insert(provider.to_owned(), replacement.clone());
        Some(replacement)
    }

    fn parse_storage_content(
        content: Option<&str>,
    ) -> Result<(AuthStorageData, bool, bool), String> {
        let Some(content) = content else {
            return Ok((AuthStorageData::new(), false, false));
        };
        // senpi `parseStorageContent` reads with `parseAuthDocument`: only the read-only store validates entries.
        let parsed = crate::auth_store_load_error::parse_auth_document(content)
            .map_err(|error| error.message())?;
        let (repaired, repaired_flag) = repair_poisoned_pool_slots(&parsed);
        let (migrated, migrated_flag) = migrate_legacy_provider_keys(&repaired);
        Ok((migrated, repaired_flag, migrated_flag))
    }

    /// Refuses a mutation of a store that is a link to another agent dir's sign-in (senpi#7815).
    ///
    /// # Errors
    /// Returns the `linked_signin:` refusal string; callers needing a typed refusal (`LinkedSignInError`) read it
    /// from `crate::linked_sign_in` directly against `storage_path`.
    fn refuse_linked(&self) -> Result<(), String> {
        match &self.storage {
            AuthStorageBackend::File(backend) => backend.refuse_linked_write(),
            AuthStorageBackend::InMemory(_) => Ok(()),
        }
    }

    /// The load seam of senpi `parseStorageContent`: after repair and the key migration, Claude logins of the
    /// retired sign-in are signed out (`signOutLegacyClaudeLogins`); mutation paths read without that step.
    fn parse_storage_load(
        content: Option<&str>,
    ) -> Result<(AuthStorageData, bool, bool, Option<String>), String> {
        let (data, repaired, migrated) = Self::parse_storage_content(content)?;
        let moved = crate::anthropic_legacy_sign_out::sign_out_legacy_claude_logins(&data);
        Ok((
            moved.data,
            repaired,
            migrated || moved.migrated,
            moved.skipped,
        ))
    }

    /// A load writes nothing back; a `linked_signin` refusal is recorded but never overwrites the parsed
    /// snapshot. senpi#7815.
    pub fn reload(&self) {
        let _load = self
            .load_lock
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let linked = self.refuse_linked().is_err();
        let mut skipped = None;
        let result: Result<(AuthStorageData, bool, bool, ReadRevision), String> =
            match &self.storage {
                AuthStorageBackend::File(backend) => backend.with_lock(|current| {
                    // The revision is computed from the bytes this load actually read (or the
                    // serialized bytes it writes back) under the store's lock, so it can never name
                    // content newer than the snapshot.
                    let (data, repaired, migrated, moved_skip) = Self::parse_storage_load(current)?;
                    skipped = moved_skip;
                    if migrated && !linked {
                        backup_auth_file(self.auth_path.as_deref(), current);
                    }
                    if (repaired || migrated) && !linked {
                        let serialized = serialize_auth_data(&data);
                        let revision = ReadRevision::Loaded(Some(content_revision(&serialized)));
                        Ok(((data, repaired, migrated, revision), Some(serialized)))
                    } else {
                        let revision = ReadRevision::Loaded(current.map(content_revision));
                        Ok(((data, repaired, migrated, revision), None))
                    }
                }),
                AuthStorageBackend::InMemory(backend) => backend.with_lock(|current| {
                    let revision = ReadRevision::Loaded(current.map(content_revision));
                    let (data, repaired, migrated, moved_skip) = Self::parse_storage_load(current)?;
                    skipped = moved_skip;
                    Ok(((data, repaired, migrated, revision), None))
                }),
            };
        if let Some(reason) = skipped {
            let message = format!(
                "A Claude login in auth.json was left unchanged because {reason}. Claude logins from the old sign-in are no longer used; sign in again with Claude: run /login anthropic-subscription."
            );
            let mut errors = self
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            if !errors.contains(&message) {
                errors.push(message);
            }
        }
        match result {
            Ok((data, _, _, revision)) => {
                *Self::lock_set(&self.notices) = unused_login_notices(&data);
                // `data` lands before `read_revision`, under the same load lock, so a reader that
                // sees the new revision always sees the snapshot it names.
                let mut cached = self
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner);
                *cached = data;
                *self
                    .read_revision
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = revision;
            }
            Err(error) => self
                .errors
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(error),
        }
    }

    /// senpi `readLatestData` (senpi#6511): loads auth.json again when another process saved a new
    /// one since this store last read it, so a sign-in saved or removed elsewhere is what this
    /// store answers.
    pub fn read_latest(&self) {
        let Some(path) = self.auth_path.as_deref() else {
            return;
        };
        let revision = get_file_content_revision(path);
        let known = self
            .read_revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        if known == ReadRevision::Loaded(revision) {
            return;
        }
        self.reload();
    }

    pub fn set_runtime_api_key(&self, provider: &str, api_key: &str) {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider.to_owned(), api_key.to_owned());
    }

    pub fn remove_runtime_api_key(&self, provider: &str) {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider);
    }

    /// Whether a non-persistent runtime API key is set for the provider. senpi's
    /// `getProviderAuthStatus` reports `source: "runtime"` for exactly this case.
    pub fn has_runtime_api_key(&self, provider: &str) -> bool {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(provider)
    }

    /// The non-persistent runtime API key for a provider, if one is set.
    pub fn runtime_api_key(&self, provider: &str) -> Option<String> {
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider)
            .cloned()
    }

    pub fn get(&self, provider: &str) -> Option<Value> {
        read_by_provider_id(
            &self
                .data
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            provider,
        )
    }

    /// senpi `AuthStorage.readForStatus`: the loaded credential for a status answer; auth.json is not
    /// read again and no key command runs.
    pub async fn read_for_status(
        &self,
        provider: &str,
        read_file: &crate::config_reference_file::ConfigReferenceFileReader,
    ) -> Result<
        Option<crate::auth_credential_values::StoredStatusCredential>,
        crate::config_reference_file::ConfigReferenceReadError,
    > {
        if self
            .runtime_api_key(provider)
            .is_some_and(|key| !key.is_empty())
        {
            return Ok(Some(
                crate::auth_credential_values::StoredStatusCredential {
                    has_key: true,
                    env: None,
                },
            ));
        }
        let credential = self.get(provider);
        crate::auth_credential_values::inspect_stored_credential(
            credential.as_ref(),
            provider,
            self.auth_path.as_deref(),
            read_file,
        )
        .await
    }

    pub fn get_provider_env(&self, provider: &str) -> Option<HashMap<String, String>> {
        credential_env(&self.get(provider)?)
    }

    /// The API key for a provider: runtime override, then stored credential, then the environment.
    pub async fn get_api_key(&self, provider: &str) -> Option<String> {
        if let Some(runtime) = self
            .runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider)
            .cloned()
        {
            return Some(runtime);
        }
        if let Some(credential) = self.get(provider)
            && let Some(key) = credential_key(&credential)
        {
            if !is_command_config_value(key) {
                return Some(key.to_owned());
            }
            let env = credential_env(&credential);
            if let Some(resolved) = resolve_config_value(key, env.as_ref()).await {
                return Some(resolved);
            }
        }
        maho_ai::env_api_keys::get_env_api_key(provider, None)
    }

    /// senpi `list`: stored credential metadata, with every runtime-override provider reported as
    /// an api-key entry (replacing any stored entry for that provider in place).
    pub fn list(&self) -> Vec<(String, CredentialKind)> {
        let mut entries: Vec<(String, CredentialKind)> = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(_, credential)| !is_signed_out_registration(credential))
            .filter_map(|(provider_id, credential)| {
                credential_kind(credential).map(|kind| (provider_id.clone(), kind))
            })
            .collect();
        let mut runtime: Vec<String> = self
            .runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .cloned()
            .collect();
        runtime.sort();
        for provider_id in runtime {
            match entries.iter_mut().find(|(id, _)| *id == provider_id) {
                Some(entry) => entry.1 = CredentialKind::ApiKey,
                None => entries.push((provider_id, CredentialKind::ApiKey)),
            }
        }
        entries
    }

    /// Stores a credential for a provider; a None value deletes the entry.
    pub fn set(&self, provider_id: &str, credential: Option<Value>) -> Result<(), String> {
        self.set_noting_replacement(provider_id, credential)
            .map(|_| ())
    }

    /// `set` that reports a replaced credential of the other kind (senpi#3448): the previous bytes are
    /// backed up first and the replacement is kept for `take_replacement`.
    pub fn set_noting_replacement(
        &self,
        provider_id: &str,
        credential: Option<Value>,
    ) -> Result<Option<CredentialReplacement>, String> {
        let mut cached = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        type Applied = (
            (AuthStorageData, Option<CredentialReplacement>),
            Option<String>,
        );
        let apply = |current: Option<&str>| -> Result<Applied, String> {
            let (mut data, _, _) = Self::parse_storage_content(current)?;
            let mut replacement = None;
            match &credential {
                Some(value) => {
                    let previous = read_by_provider_id(&data, provider_id);
                    replacement =
                        self.note_replacement(provider_id, data.get(provider_id), value, current);
                    clear_shadowed_provider_keys(
                        &mut data,
                        provider_id,
                        provider_id,
                        previous.as_ref(),
                        value,
                    );
                    data.insert(provider_id.to_owned(), value.clone());
                }
                None => {
                    remove_provider_keys(&mut data, provider_id);
                }
            }
            let serialized = serialize_auth_data(&data);
            Ok(((data, replacement), Some(serialized)))
        };
        let outcome = match &self.storage {
            AuthStorageBackend::File(backend) => backend.with_lock(apply),
            AuthStorageBackend::InMemory(backend) => backend.with_lock(apply),
        };
        match outcome {
            Ok((data, replacement)) => {
                *cached = data;
                Ok(replacement)
            }
            Err(error) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.clone());
                Err(error)
            }
        }
    }

    /// senpi#7407 `deleteLogin`: removes the provider's credential only while it still carries `login_id`, compared
    /// under the store's write lock. `false` when the stored sign-in is another one (or none): nothing changed.
    pub fn delete_login(&self, provider_id: &str, login_id: &str) -> Result<bool, String> {
        // senpi#7815: a linked store is the owner's — `logout` refuses it, and so must this path, or a sign-out
        // confirmed against the owner's sign-in would delete the owner's credential.
        self.refuse_linked()?;
        let mut cached = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        type Applied = ((AuthStorageData, bool), Option<String>);
        let apply = |current: Option<&str>| -> Result<Applied, String> {
            let (mut data, _, _) = Self::parse_storage_content(current)?;
            // The stored sign-in may live under a legacy spelling (senpi#6644): compare there, and a
            // match removes every spelling so no readable copy survives the sign-out.
            let Some(key) = stored_provider_key(&data, provider_id) else {
                return Ok(((data, false), None));
            };
            if data
                .get(&key)
                .and_then(|credential| credential.get("loginId"))
                .and_then(Value::as_str)
                != Some(login_id)
            {
                return Ok(((data, false), None));
            }
            remove_provider_keys(&mut data, provider_id);
            let serialized = serialize_auth_data(&data);
            Ok(((data, true), Some(serialized)))
        };
        let outcome = match &self.storage {
            AuthStorageBackend::File(backend) => backend.with_lock(apply),
            AuthStorageBackend::InMemory(backend) => backend.with_lock(apply),
        };
        match outcome {
            Ok((data, deleted)) => {
                *cached = data;
                drop(cached);
                if deleted {
                    self.remove_runtime_api_key(provider_id);
                }
                Ok(deleted)
            }
            Err(error) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.clone());
                Err(error)
            }
        }
    }

    /// Atomically appends a completed OAuth login to the provider's credential pool.
    /// The receipt is returned only after the serialized auth.json write succeeds.
    pub async fn append_oauth_account(
        &self,
        provider_id: &str,
        credential: OAuthCredential,
        signal: Option<AbortSignal>,
    ) -> Result<Option<AccountLoginReceipt>, String> {
        self.append_login_account(provider_id, Credential::OAuth(credential), signal)
            .await
    }

    /// senpi `Models.login`'s `credentials.modify(appendLoginSlot)`: appends a completed api-key
    /// or OAuth login to the provider's credential pool (`login-N` beside existing slots). The
    /// receipt is returned only after the serialized auth.json write succeeds.
    pub async fn append_login_account(
        &self,
        provider_id: &str,
        flat: Credential,
        signal: Option<AbortSignal>,
    ) -> Result<Option<AccountLoginReceipt>, String> {
        let _mutation = self.account_mutation.lock().await;
        if let Some(signal) = &signal {
            signal.throw_if_aborted().map_err(|reason| reason.message)?;
        }
        let mut receipt = None;
        let apply = |current: Option<&str>| -> Result<(AuthStorageData, Option<String>), String> {
            if let Some(signal) = &signal {
                signal.throw_if_aborted().map_err(|reason| reason.message)?;
            }
            let (mut data, _, _) = Self::parse_storage_content(current)?;
            let raw_content = current;
            let stored_value = data.get(provider_id).cloned();
            // A pool holds one kind: a login of the other kind replaces the credential instead of
            // joining it as a slot nothing can project (senpi#3448); the replaced bytes are backed up.
            let flat_kind = match flat {
                Credential::OAuth(_) => CredentialKind::Oauth,
                _ => CredentialKind::ApiKey,
            };
            let replaces = stored_value
                .as_ref()
                .and_then(credential_kind)
                .is_some_and(|kind| kind != flat_kind);
            if replaces {
                let probe = serde_json::json!({ "type": if flat_kind == CredentialKind::Oauth { "oauth" } else { "api_key" } });
                self.note_replacement(provider_id, stored_value.as_ref(), &probe, raw_content);
            }
            let current = stored_value
                .filter(|_| !replaces)
                .map(|value| {
                    serde_json::from_value::<maho_ai::auth::pool::slots::PooledCredential>(value)
                        .map_err(|error| error.to_string())
                })
                .transpose()?;
            let pooled = maho_ai::auth::pool::slots::PooledCredential::from(flat.clone());
            let next =
                maho_ai::auth::pool::slots::append_login_slot(current, pooled, |name, origin| {
                    receipt = Some(AccountLoginReceipt {
                        provider_id: provider_id.to_owned(),
                        name: name.to_owned(),
                        origin: match origin {
                            maho_ai::auth::pool::slots::LoginSlotOrigin::Generated => {
                                AccountLoginOrigin::Generated
                            }
                            maho_ai::auth::pool::slots::LoginSlotOrigin::Provider => {
                                AccountLoginOrigin::Provider
                            }
                            maho_ai::auth::pool::slots::LoginSlotOrigin::Replaced => {
                                AccountLoginOrigin::Replaced
                            }
                        },
                    });
                })?;
            let stored = serde_json::to_value(next.to_stored_credential())
                .map_err(|error| error.to_string())?;
            data.insert(provider_id.to_owned(), stored);
            Ok((data.clone(), Some(serialize_auth_data(&data))))
        };
        let mut cached = self
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let result: Result<AuthStorageData, String> = match &self.storage {
            AuthStorageBackend::File(backend) => backend.with_lock(apply),
            AuthStorageBackend::InMemory(backend) => backend.with_lock(apply),
        };
        match result {
            Ok(data) => {
                *cached = data;
                Ok(receipt)
            }
            Err(error) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.clone());
                Err(error)
            }
        }
    }

    /// senpi `modify`: reads the provider's stored credential, runs `f`, and writes the result in one
    /// critical section under the auth.json file lock, so a credential rotated by another process
    /// between the read and the write cannot be overwritten. `f` returning `None` leaves the entry
    /// unchanged and yields the current value.
    pub async fn modify_credential<F, Fut>(
        &self,
        provider_id: &str,
        f: F,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce(Option<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        self.mutate_credential(provider_id, f, false).await
    }

    /// Mutates the latest stored credential, deleting on `None`, under the account and file locks.
    /// Unlike `modify_credential`, this method acquires `account_mutation` itself.
    ///
    /// # Errors
    /// Returns storage, serialization, or callback errors without committing a callback failure.
    pub async fn modify_or_delete_credential<F, Fut>(
        &self,
        provider_id: &str,
        f: F,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce(Option<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        let _mutation = self.account_mutation.lock().await;
        self.modify_or_delete_credential_held(provider_id, f).await
    }

    /// [`Self::modify_or_delete_credential`] for a caller that already holds `account_mutation`, which
    /// is not reentrant.
    pub(crate) async fn modify_or_delete_credential_held<F, Fut>(
        &self,
        provider_id: &str,
        f: F,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce(Option<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        self.mutate_credential(provider_id, f, true).await
    }

    async fn mutate_credential<F, Fut>(
        &self,
        provider_id: &str,
        f: F,
        delete_on_none: bool,
    ) -> Result<Option<Value>, String>
    where
        F: FnOnce(Option<Value>) -> Fut,
        Fut: std::future::Future<Output = Result<Option<Value>, String>>,
    {
        let outcome: Result<(AuthStorageData, Option<Value>), String> = match &self.storage {
            AuthStorageBackend::File(backend) => {
                backend
                    .with_lock_async(async move |current| {
                        let (mut data, _, _) = Self::parse_storage_content(current)?;
                        // The write acts on the credential as reads find it and is written back under
                        // the key it was found under, so the load seam's key migration stays the only
                        // place a legacy key moves (senpi#6644).
                        let key = stored_provider_key(&data, provider_id)
                            .unwrap_or_else(|| provider_id.to_owned());
                        let existing = data.get(&key).cloned();
                        let Some(next) = f(existing.clone()).await? else {
                            if delete_on_none {
                                remove_provider_keys(&mut data, provider_id);
                                let serialized = serialize_auth_data(&data);
                                return Ok(((data, None), Some(serialized)));
                            }
                            return Ok(((data, existing), None));
                        };
                        self.note_replacement(provider_id, existing.as_ref(), &next, current);
                        clear_shadowed_provider_keys(
                            &mut data,
                            provider_id,
                            &key,
                            existing.as_ref(),
                            &next,
                        );
                        data.insert(key, next.clone());
                        let serialized = serialize_auth_data(&data);
                        Ok(((data, Some(next)), Some(serialized)))
                    })
                    .await
            }
            AuthStorageBackend::InMemory(backend) => {
                let content = backend.content();
                match Self::parse_storage_content(content.as_deref()) {
                    Err(error) => Err(error),
                    Ok((mut data, _, _)) => {
                        let key = stored_provider_key(&data, provider_id)
                            .unwrap_or_else(|| provider_id.to_owned());
                        let existing = data.get(&key).cloned();
                        match f(existing.clone()).await {
                            Err(error) => Err(error),
                            Ok(None) if delete_on_none => {
                                remove_provider_keys(&mut data, provider_id);
                                let serialized = serialize_auth_data(&data);
                                backend
                                    .with_lock(|_| Ok(((), Some(serialized))))
                                    .map(|()| (data, None))
                            }
                            Ok(None) => Ok((data, existing)),
                            Ok(Some(next)) => {
                                self.note_replacement(
                                    provider_id,
                                    existing.as_ref(),
                                    &next,
                                    content.as_deref(),
                                );
                                clear_shadowed_provider_keys(
                                    &mut data,
                                    provider_id,
                                    &key,
                                    existing.as_ref(),
                                    &next,
                                );
                                data.insert(key, next.clone());
                                let serialized = serialize_auth_data(&data);
                                backend
                                    .with_lock(|_| Ok(((), Some(serialized))))
                                    .map(|()| (data, Some(next)))
                            }
                        }
                    }
                }
            }
        };
        match outcome {
            Ok((data, result)) => {
                *self
                    .data
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) = data;
                Ok(result)
            }
            Err(error) => {
                self.errors
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .push(error.clone());
                Err(error)
            }
        }
    }

    /// senpi `delete`: drops the runtime override as well as the stored credential.
    pub fn delete(&self, provider_id: &str) -> Result<(), String> {
        self.remove_runtime_api_key(provider_id);
        self.set(provider_id, None)
    }

    pub fn set_many(&mut self, credentials: &[(String, Value)]) -> Result<(), String> {
        for (provider_id, credential) in credentials {
            self.set(provider_id, Some(credential.clone()))?;
        }
        Ok(())
    }

    pub fn has(&self, provider_id: &str) -> bool {
        self.get(provider_id)
            .is_some_and(|credential| !is_signed_out_registration(&credential))
    }

    pub fn set_cached(&mut self, provider_id: &str, credential: Value) {
        self.data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.to_owned(), credential);
    }

    /// Records the file revision the in-memory snapshot was read from.
    /// The content revision of auth.json this store last loaded, so a caller that just called
    /// `read_latest()` records the revision of the snapshot it actually holds (senpi#6511).
    pub fn revision(&self) -> Option<String> {
        match self
            .read_revision
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
        {
            ReadRevision::Loaded(revision) => revision,
            ReadRevision::Unloaded => None,
        }
    }

    pub fn register_oauth_provider(&self, provider_id: &str, oauth: Arc<dyn OAuthAuth>) {
        self.extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert(provider_id.to_string(), oauth);
    }

    pub fn unregister_oauth_provider(&self, provider_id: &str) {
        self.extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider_id);
    }

    pub fn get_oauth_providers(
        &self,
    ) -> Result<Vec<OAuthProviderInfo>, maho_ai::models::ModelsError> {
        let dynamic = self
            .extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let mut results: Vec<OAuthProviderInfo> = dynamic
            .iter()
            .map(|(id, oauth)| OAuthProviderInfo {
                id: id.clone(),
                name: oauth.name().to_string(),
            })
            .collect();
        // senpi `getOAuthProviders`: builtins are every builtin provider that declares OAuth, named
        // by that OAuth method (so Radius is included and names match the login flow).
        for provider in maho_ai::providers::all::builtin_providers()? {
            let Some(oauth) = provider.auth().and_then(|auth| auth.oauth.as_ref()) else {
                continue;
            };
            if !dynamic.contains_key(provider.id()) {
                results.push(OAuthProviderInfo {
                    id: provider.id().to_owned(),
                    name: oauth.name().to_owned(),
                });
            }
        }
        Ok(results)
    }

    /// `login` with this installation's device id handed to the flow (senpi#7133: Sign in with ChatGPT names it
    /// over RPC as the TUI does, instead of failing with "requires a device ID").
    pub async fn login_with_device_id(
        &self,
        provider_id: &str,
        callbacks: Arc<dyn OAuthLoginCallbacks>,
        device_id: Option<String>,
    ) -> Result<(), String> {
        self.login_inner(provider_id, callbacks, device_id).await
    }

    pub async fn login(
        &self,
        provider_id: &str,
        callbacks: Arc<dyn OAuthLoginCallbacks>,
    ) -> Result<(), String> {
        self.login_inner(provider_id, callbacks, None).await
    }

    async fn login_inner(
        &self,
        provider_id: &str,
        callbacks: Arc<dyn OAuthLoginCallbacks>,
        device_id: Option<String>,
    ) -> Result<(), String> {
        let dynamic = self
            .extension_oauth_providers
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(provider_id)
            .cloned();
        let oauth = match dynamic {
            Some(flow) => flow,
            None => maho_ai::auth::oauth::load::load_builtin_oauth(provider_id)
                .await
                .map_err(|err| err.to_string())?
                .ok_or_else(|| format!("Unknown OAuth provider: {provider_id}"))?,
        };
        let signal = callbacks
            .signal()
            .unwrap_or_else(|| AbortController::new().signal());
        let interaction = match device_id {
            Some(device_id) => ProviderAuthInteraction::new(
                signal.clone(),
                Arc::new(LegacyInteraction {
                    callbacks,
                    signal: signal.clone(),
                }),
            )
            .with_device_id(device_id),
            None => ProviderAuthInteraction::new(
                signal.clone(),
                Arc::new(LegacyInteraction { callbacks, signal }),
            ),
        };
        let before = self.get(provider_id);
        let credential = oauth
            .login(&interaction)
            .await
            .map_err(|err| err.to_string())?;
        // senpi#7407: every sign-in stores a fresh `loginId`, as `login_api_key` does, so `get_auth_providers`
        // carries one on OAuth rows too and `logout { expectedLoginId }` can confirm it.
        let credential = maho_ai::auth::pool::login_id::stamp_login(Credential::OAuth(credential));
        let val = serde_json::to_value(credential).map_err(|err| err.to_string())?;
        self.set(provider_id, Some(val))?;
        if let Some(auth_path) = self.auth_path.as_deref()
            && let Some(parent) = Path::new(auth_path).parent()
        {
            let state_path = parent
                .join(crate::credential_pool::state_store::CREDENTIAL_POOL_STATE_FILENAME)
                .to_string_lossy()
                .into_owned();
            let after = self.get(provider_id);
            let retire: std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send + '_>> =
                Box::pin(
                    crate::credential_pool::state_store::retire_login_slot_health(
                        &state_path,
                        provider_id,
                        before.as_ref(),
                        after.as_ref(),
                    ),
                );
            retire.await;
        }
        Ok(())
    }

    pub async fn oauth_login(
        &self,
        provider_id: &str,
        callbacks: Arc<dyn OAuthLoginCallbacks>,
    ) -> Result<(), String> {
        self.login(provider_id, callbacks).await
    }

    pub fn logout(&self, provider: &str) -> Result<(), String> {
        // senpi#7815: a linked store is the owner's — a sign-out here would remove the owner's sign-in.
        self.refuse_linked()?;
        self.runtime_overrides
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .remove(provider);
        self.delete(provider)
    }

    pub fn oauth_logout(&self, provider: &str) -> Result<(), String> {
        self.logout(provider)
    }
}
/// One-shot auth.json provider-key migration for the provider rename: a credential stored under a
/// legacy provider id is rewritten under its canonical id, moved VERBATIM. Completion is derived
/// from the data, not a marker, so an older binary re-introducing a legacy key still migrates.
pub fn migrate_legacy_provider_keys(data: &AuthStorageData) -> (AuthStorageData, bool) {
    let mut next: Option<AuthStorageData> = None;
    for (legacy_id, canonical_id) in maho_ai::legacy_provider_ids::LEGACY_PROVIDER_IDS {
        let Some(legacy) = data.get(*legacy_id) else {
            continue;
        };
        if !legacy.is_object() {
            continue;
        }
        let target = next.get_or_insert_with(|| data.clone());
        target.remove(*legacy_id);
        if !target.contains_key(*canonical_id) {
            target.insert((*canonical_id).to_owned(), legacy.clone());
        }
    }
    match next {
        Some(next) => (next, true),
        None => (data.clone(), false),
    }
}

/// Timestamped 0o600 copy of the pre-migration bytes, written before the migrated document replaces
/// them. A same-millisecond collision gets a numeric suffix instead of overwriting the backup.
pub fn backup_auth_file(auth_path: Option<&str>, content: Option<&str>) -> Option<String> {
    let auth_path = auth_path?;
    let content = content?;
    let stamp = chrono::Utc::now()
        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true)
        .replace([':', '.'], "-");
    let mut backup_path = format!("{auth_path}.backup-{stamp}");
    let mut attempt = 1;
    while Path::new(&backup_path).exists() {
        backup_path = format!("{auth_path}.backup-{stamp}-{attempt}");
        attempt += 1;
    }
    write_auth_file(&backup_path, content).ok()?;
    Some(backup_path)
}

#[cfg(test)]
mod tests {
    use super::*;
    use maho_ai::auth::types::OAuthCredential;
    use serde_json::json;

    fn api_key(key: &str) -> Value {
        json!({ "type": "api_key", "key": key })
    }

    #[tokio::test]
    async fn conditional_delete_holds_file_lock_through_callback_and_commit() {
        // Given independent storage instances sharing one auth.json file.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json").to_string_lossy().into_owned();
        let deleting = AuthStorage::create(&path);
        deleting.set("p", Some(api_key("old"))).expect("seed");
        let writing = AuthStorage::create(&path);
        let (entered_tx, entered_rx) = tokio::sync::oneshot::channel();
        let (release_tx, release_rx) = tokio::sync::oneshot::channel();
        let deletion = deleting.modify_or_delete_credential("p", move |current| async move {
            assert_eq!(current, Some(api_key("old")));
            entered_tx.send(()).expect("entry subscriber");
            release_rx.await.expect("release");
            Ok(None)
        });
        tokio::pin!(deletion);
        assert!(futures::poll!(deletion.as_mut()).is_pending());
        tokio::time::timeout(std::time::Duration::from_secs(5), entered_rx)
            .await
            .expect("entry deadline")
            .expect("entered");
        let login = writing.modify_credential("p", |current| async move {
            assert_eq!(current, None);
            Ok(Some(api_key("new")))
        });
        tokio::pin!(login);
        assert!(futures::poll!(login.as_mut()).is_pending());
        // When the suspended deletion commits and releases the cross-instance file lock.
        release_tx.send(()).expect("release subscriber");
        assert!(
            tokio::time::timeout(std::time::Duration::from_secs(5), deletion)
                .await
                .expect("delete deadline")
                .expect("delete")
                .is_none()
        );
        tokio::time::timeout(std::time::Duration::from_secs(5), login)
            .await
            .expect("login deadline")
            .expect("login");
        // Then the later login observes the deletion and survives on disk.
        assert_eq!(read_stored_credential("p", &path), Some(api_key("new")));
    }

    #[tokio::test]
    async fn conditional_mutation_distinguishes_noop_delete_and_failure() {
        // Given file and memory stores with a credential and an unrelated provider.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json");
        for storage in [
            AuthStorage::create(&path.to_string_lossy()),
            AuthStorage::in_memory(AuthStorageData::new()),
        ] {
            storage.set("p", Some(api_key("old"))).expect("seed");
            storage
                .set("other", Some(api_key("keep")))
                .expect("seed sibling");
            // When a no-op and a failed conditional mutation precede an explicit deletion.
            let unchanged = storage
                .modify_credential("p", |_| async { Ok(None) })
                .await
                .expect("no-op");
            assert_eq!(unchanged, Some(api_key("old")));
            let failure = storage
                .modify_or_delete_credential("p", |_| async { Err("callback failed".to_owned()) })
                .await;
            assert!(failure.is_err());
            assert_eq!(storage.get("p"), Some(api_key("old")));
            let deleted = storage
                .modify_or_delete_credential("p", |_| async { Ok(None) })
                .await
                .expect("delete");
            // Then deletion removes only its provider, in the cache and persistent backend.
            assert_eq!(deleted, None);
            assert_eq!(storage.get("p"), None);
            assert_eq!(storage.get("other"), Some(api_key("keep")));
            let persisted = storage
                .modify_credential("p", |current| async move {
                    assert_eq!(current, None);
                    Ok(None)
                })
                .await
                .expect("latest backend read");
            assert_eq!(persisted, None);
        }
    }

    #[test]
    fn parses_a_valid_store_and_rejects_malformed_credentials() {
        let data =
            parse_auth_json("{\"anthropic\":{\"type\":\"api_key\",\"key\":\"k\"}}").expect("data");
        assert_eq!(
            credential_kind(&data["anthropic"]),
            Some(CredentialKind::ApiKey)
        );
        assert_eq!(credential_key(&data["anthropic"]), Some("k"));

        assert_eq!(
            parse_auth_json("[]").expect_err("error"),
            "Invalid auth.json: expected an object"
        );
        assert_eq!(
            parse_auth_json("{\"x\":{\"type\":\"nope\"}}").expect_err("error"),
            "Invalid auth.json credential for provider \"x\""
        );
        assert!(parse_auth_json("{\"x\":{\"type\":\"api_key\",\"key\":5}}").is_err());
        assert!(parse_auth_json("{\"x\":{\"type\":\"api_key\",\"env\":{\"a\":1}}}").is_err());
        assert!(parse_auth_json("{\"x\":{\"type\":\"oauth\",\"access\":\"a\"}}").is_err());
        assert!(
            parse_auth_json(
                "{\"x\":{\"type\":\"oauth\",\"access\":\"a\",\"refresh\":\"r\",\"expires\":1}}"
            )
            .is_ok()
        );
        assert!(
            parse_auth_json("not json")
                .expect_err("error")
                .starts_with("Failed to read auth.json: ")
        );
    }

    #[test]
    fn reads_a_credential_under_the_canonical_then_the_legacy_key() {
        let mut data = AuthStorageData::new();
        data.insert("claude-sdk-oauth".to_owned(), api_key("legacy"));
        assert_eq!(
            credential_key(
                &read_by_provider_id(&data, "anthropic-subscription").expect("credential")
            ),
            Some("legacy")
        );
        assert!(read_by_provider_id(&data, "missing").is_none());
        data.insert("anthropic-subscription".to_owned(), api_key("canonical"));
        assert_eq!(
            credential_key(
                &read_by_provider_id(&data, "anthropic-subscription").expect("credential")
            ),
            Some("canonical")
        );
    }

    #[test]
    fn removal_reaches_every_spelling_of_a_provider_and_leaves_siblings_alone() {
        // Given: the same provider stored under both its canonical and its legacy id.
        let mut data = AuthStorageData::new();
        data.insert("chatgpt-subscription".to_owned(), api_key("canonical"));
        data.insert("openai-codex".to_owned(), api_key("legacy"));
        data.insert("openai".to_owned(), api_key("sibling"));

        // Then: both spellings are keys the provider is stored under, and a read prefers the canonical.
        assert_eq!(
            provider_key_spellings("chatgpt-subscription"),
            vec!["chatgpt-subscription".to_owned(), "openai-codex".to_owned()]
        );
        assert_eq!(
            credential_key(&read_by_provider_id(&data, "chatgpt-subscription").expect("read")),
            Some("canonical")
        );

        // When: the provider is removed.
        remove_provider_keys(&mut data, "chatgpt-subscription");

        // Then: neither spelling survives, so a read cannot fall back to the legacy copy, and the
        // unrelated provider is untouched.
        assert!(read_by_provider_id(&data, "chatgpt-subscription").is_none());
        assert!(!data.contains_key("openai-codex"));
        assert!(data.contains_key("openai"));
    }

    #[tokio::test]
    async fn a_credential_stored_under_the_legacy_id_is_read_and_removed_like_the_canonical_one() {
        // Given: a legacy-keyed entry the load seam's key migration leaves alone (it is not an
        // object), beside an unrelated provider.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(
            &path,
            json!({"openai-codex": "legacy-value", "openai": api_key("sibling")}).to_string(),
        )
        .expect("auth.json");
        let storage = AuthStorage::create(&path);

        // Then: reads reach it, so presence does too.
        assert_eq!(
            storage.get("chatgpt-subscription"),
            Some(json!("legacy-value"))
        );
        assert!(storage.has("chatgpt-subscription"));

        // When: the provider is removed.
        storage.delete("chatgpt-subscription").expect("remove");

        // Then: the legacy key is gone from memory and from the file, and the sibling survives.
        assert!(storage.get("chatgpt-subscription").is_none());
        assert!(!storage.has("chatgpt-subscription"));
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read auth.json"))
                .expect("json");
        assert!(stored.get("openai-codex").is_none());
        assert_eq!(stored["openai"], api_key("sibling"));
    }

    #[test]
    fn a_sign_out_clears_a_shadowed_duplicate_under_the_legacy_key() {
        // Given: the canonical entry signed in, and a stale pooled duplicate under the legacy id.
        let mut data = AuthStorageData::new();
        let pool = |work_access: &str, personal_access: &str| {
            json!({"type": "oauth", "access": work_access, "refresh": "r", "idToken": "id",
            "accounts": [
                {"name": "work", "access": work_access, "refresh": "r"},
                {"name": "personal", "access": personal_access, "refresh": "s"}
            ]})
        };
        data.insert("chatgpt-subscription".to_owned(), pool("a", "b"));
        data.insert("openai-codex".to_owned(), pool("stale", "stale-b"));
        let next = json!({"type": "oauth", "access": "a", "refresh": "r", "accounts": [
            {"name": "work", "access": "", "refresh": "", "signedOut": true},
            {"name": "personal", "access": "b", "refresh": "s"}
        ]});

        // When: one account is signed out.
        let current = data["chatgpt-subscription"].clone();
        clear_shadowed_provider_keys(
            &mut data,
            "chatgpt-subscription",
            "chatgpt-subscription",
            Some(&current),
            &next,
        );

        // Then: the same account is signed out under the legacy id and no token survives for it,
        // while the sibling account and the provider itself stay signed in.
        let shadow = &data["openai-codex"];
        assert_eq!(shadow["accounts"][0]["access"], "");
        assert_eq!(shadow["accounts"][0]["refresh"], "");
        assert_eq!(shadow["accounts"][0]["signedOut"], true);
        assert_eq!(shadow["accounts"][1]["access"], "stale-b");
        assert!(!is_signed_out_registration(&next));

        // When: the last account signs out too.
        let full = json!({"type": "oauth", "access": "", "refresh": "", "signedOut": true,
        "accounts": [
            {"name": "work", "access": "", "refresh": "", "signedOut": true},
            {"name": "personal", "access": "", "refresh": "", "signedOut": true}
        ]});
        let current = data["chatgpt-subscription"].clone();
        clear_shadowed_provider_keys(
            &mut data,
            "chatgpt-subscription",
            "chatgpt-subscription",
            Some(&current),
            &full,
        );

        // Then: the whole duplicate is signed out, flat fields and every account.
        let shadow = &data["openai-codex"];
        assert_eq!(shadow["access"], "");
        assert_eq!(shadow["refresh"], "");
        assert_eq!(shadow["signedOut"], true);
        assert!(shadow.get("idToken").is_none());
        assert_eq!(shadow["accounts"][1]["signedOut"], true);
    }

    #[test]
    fn migrates_legacy_provider_keys_verbatim_and_lets_the_canonical_entry_win() {
        let mut data = AuthStorageData::new();
        data.insert("openai-codex".to_owned(), json!({ "type": "api_key", "key": "k", "accounts": [ { "name": "login-1" } ], "pinned": "login-1" }));
        let (migrated, flag) = migrate_legacy_provider_keys(&data);
        assert!(flag);
        assert!(!migrated.contains_key("openai-codex"));
        assert_eq!(migrated["chatgpt-subscription"]["pinned"], "login-1");
        assert_eq!(
            migrated["chatgpt-subscription"]["accounts"][0]["name"],
            "login-1"
        );

        let (again, flag) = migrate_legacy_provider_keys(&migrated);
        assert!(!flag);
        assert_eq!(again, migrated);

        let mut conflict = AuthStorageData::new();
        conflict.insert("openai-codex".to_owned(), api_key("legacy"));
        conflict.insert("chatgpt-subscription".to_owned(), api_key("canonical"));
        let (resolved, flag) = migrate_legacy_provider_keys(&conflict);
        assert!(flag);
        assert_eq!(
            credential_key(&resolved["chatgpt-subscription"]),
            Some("canonical")
        );
        assert!(!resolved.contains_key("openai-codex"));

        let mut non_object = AuthStorageData::new();
        non_object.insert("openai-codex".to_owned(), Value::from("inspect me"));
        let (untouched, flag) = migrate_legacy_provider_keys(&non_object);
        assert!(!flag);
        assert!(untouched.contains_key("openai-codex"));
    }

    #[test]
    fn heals_a_poisoned_pool_slot_carrying_the_managed_sentinel() {
        let data = parse_auth_json(
            "{\"anthropic-subscription\":{\"type\":\"oauth\",\"access\":\"anthropic-subscription-managed\",\"refresh\":\"anthropic-subscription-managed\",\"expires\":0,\"pinned\":\"login-1\",\"accounts\":[{\"name\":\"login-1\",\"access\":\"anthropic-subscription-managed\",\"refresh\":\"anthropic-subscription-managed\"},{\"name\":\"login-2\",\"access\":\"real\",\"refresh\":\"r\"}]},\"anthropic\":{\"type\":\"api_key\",\"key\":\"flat\",\"accounts\":[{\"name\":\"default\",\"key\":\"flat\"}]}}",
        )
        .expect("data");
        let (repaired, flag) = repair_poisoned_pool_slots(&data);
        assert!(flag);
        let accounts = repaired["anthropic-subscription"]["accounts"]
            .as_array()
            .expect("accounts");
        assert_eq!(accounts.len(), 1);
        assert_eq!(accounts[0]["name"], "login-2");
        assert!(repaired["anthropic-subscription"].get("pinned").is_none());
        assert_eq!(
            repaired["anthropic"]["accounts"]
                .as_array()
                .expect("accounts")
                .len(),
            1
        );
        let (_again, flag) = repair_poisoned_pool_slots(&repaired);
        assert!(!flag);
    }

    #[test]
    fn windows_rename_onto_a_held_file_keeps_the_original_error_and_says_it_was_not_saved() {
        let denied = std::io::Error::from(std::io::ErrorKind::PermissionDenied);
        let sharing_violation = std::io::Error::from_raw_os_error(32);
        for error in [denied, sharing_violation] {
            let message = rename_failure_message(&error, true);
            assert_ne!(message, error.to_string());
            assert!(message.ends_with(&error.to_string()), "{message}");
            assert_eq!(rename_failure_message(&error, false), error.to_string());
        }
        let missing = std::io::Error::from(std::io::ErrorKind::NotFound);
        assert_eq!(rename_failure_message(&missing, true), missing.to_string());
    }

    #[test]
    #[cfg(unix)]
    fn writes_the_store_with_mode_600_and_preserves_a_wider_existing_mode() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        write_auth_file(&path, "{}").expect("write");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o600
        );
        set_mode(&path, 0o640).expect("mode");
        write_auth_file(&path, "{\"a\":1}").expect("write");
        assert_eq!(
            std::fs::metadata(&path)
                .expect("metadata")
                .permissions()
                .mode()
                & 0o777,
            0o640
        );
        let leftovers: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.ends_with(".tmp"))
            .collect();
        assert!(leftovers.is_empty());
    }

    #[test]
    fn the_file_backend_creates_the_parent_directory_and_the_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp
            .path()
            .join("agent/auth.json")
            .to_string_lossy()
            .into_owned();
        let backend = FileAuthStorageBackend::new(&path);
        backend
            .with_lock(|current| {
                assert_eq!(current, Some("{}"));
                Ok(((), None))
            })
            .expect("lock");
        assert!(Path::new(&path).exists());
    }

    #[tokio::test]
    async fn the_async_backend_writes_the_next_document() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let backend = FileAuthStorageBackend::new(&path);
        backend
            .with_lock_async(async |_current| Ok(((), Some("{\"a\":1}".to_owned()))))
            .await
            .expect("write");
        assert_eq!(std::fs::read_to_string(&path).expect("read"), "{\"a\":1}");
    }

    #[test]
    fn read_stored_credential_is_a_one_off_read_without_resolution() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(
            &path,
            "{\"anthropic\":{\"type\":\"api_key\",\"key\":\"!cmd\"}}",
        )
        .expect("write");
        let credential = read_stored_credential("anthropic", &path).expect("credential");
        assert_eq!(credential_key(&credential), Some("!cmd"));
        assert!(read_stored_credential("missing", &path).is_none());
        assert!(read_stored_credential("anthropic", "/definitely/not/here.json").is_none());
    }

    #[test]
    fn a_read_only_store_reads_and_refuses_mutations() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(
            &path,
            "{\"anthropic\":{\"type\":\"api_key\",\"key\":\"k\"}}",
        )
        .expect("write");
        let store = ReadOnlyAuthStorage::new(&path).expect("store");
        assert_eq!(
            store.list(),
            vec![("anthropic".to_owned(), CredentialKind::ApiKey)]
        );
        assert_eq!(store.modify().expect_err("error"), READ_ONLY_ERROR);
        assert_eq!(store.delete().expect_err("error"), READ_ONLY_ERROR);
        assert!(ReadOnlyAuthStorage::new("/definitely/not/here.json").is_err());
    }

    #[tokio::test]
    async fn the_auth_storage_sets_reads_and_deletes_credentials() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let storage = AuthStorage::create(&path);
        assert!(storage.get("anthropic").is_none());
        storage
            .set("anthropic", Some(api_key("stored")))
            .expect("set");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("stored")
        );
        assert_eq!(
            storage.list(),
            vec![("anthropic".to_owned(), CredentialKind::ApiKey)]
        );
        assert!(storage.has("anthropic"));

        storage.set_runtime_api_key("anthropic", "runtime");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("runtime")
        );
        storage.remove_runtime_api_key("anthropic");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("stored")
        );

        storage.delete("anthropic").expect("delete");
        assert!(storage.get("anthropic").is_none());
        let persisted = std::fs::read_to_string(&path).expect("read");
        assert_eq!(persisted, "{}\n");
    }

    #[tokio::test]
    async fn append_oauth_account_preserves_existing_accounts_and_pin_on_disk() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let storage = AuthStorage::create(&path);
        storage.set("chatgpt-subscription", Some(json!({
            "type": "oauth", "access": "first-a", "refresh": "first-r", "expires": 1.0,
            "accounts": [{"name":"default","access":"first-a","refresh":"first-r","expires":1.0,"source":"login"}],
            "pinned": "default"
        }))).expect("seed");

        let receipt = storage
            .append_oauth_account(
                "chatgpt-subscription",
                OAuthCredential::new("second-a", "second-r", 2.0),
                None,
            )
            .await
            .expect("append")
            .expect("generated account receipt");

        assert_eq!(receipt.provider_id, "chatgpt-subscription");
        assert_eq!(receipt.name, "login-2");
        assert_eq!(receipt.origin, AccountLoginOrigin::Generated);
        let disk: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read persisted auth"))
                .expect("json");
        assert_eq!(disk["chatgpt-subscription"]["pinned"], "default");
        assert_eq!(
            disk["chatgpt-subscription"]["accounts"]
                .as_array()
                .expect("accounts")
                .len(),
            2
        );
        assert_eq!(
            disk["chatgpt-subscription"]["accounts"][1]["access"],
            "second-a"
        );
        assert_eq!(
            storage.get("chatgpt-subscription").expect("cached pool")["accounts"]
                .as_array()
                .expect("accounts")
                .len(),
            2
        );
    }

    #[tokio::test]
    async fn api_key_login_preserves_pool_metadata_without_environment_relocation() {
        let initial = json!({"type":"api_key","key":"first","accounts":[{"name":"default","key":"first"}],"pinned":"default","providerMetadata":{"tenant":"t"}});
        let storage =
            AuthStorage::in_memory(AuthStorageData::from_iter([("p".into(), initial.clone())]));
        let credential = maho_ai::auth::types::ApiKeyCredential {
            key: Some("second".into()),
            ..Default::default()
        };
        let receipt = storage
            .append_login_account("p", Credential::ApiKey(credential), None)
            .await
            .expect("append")
            .expect("receipt");
        let stored = storage.get("p").expect("stored pool");
        assert_eq!(receipt.name, "login-2");
        assert_eq!(stored["accounts"][1]["key"], "second");
        assert_eq!(stored["pinned"], "default");
        assert_eq!(stored["providerMetadata"], initial["providerMetadata"]);
        assert!(stored.get("env").is_none());
    }

    #[tokio::test]
    async fn append_oauth_account_rejects_cancellation_without_changing_disk_or_cache() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let initial = "{\n  \"chatgpt-subscription\": {\n    \"type\": \"oauth\",\n    \"access\": \"first-a\",\n    \"refresh\": \"first-r\",\n    \"expires\": 1.0\n  }\n}\n";
        std::fs::write(&path, initial).expect("seed auth file");
        let storage = AuthStorage::create(&path);
        let controller = AbortController::new();
        controller.abort(None);

        let error = storage
            .append_oauth_account(
                "chatgpt-subscription",
                OAuthCredential::new("second-a", "second-r", 2.0),
                Some(controller.signal()),
            )
            .await
            .expect_err("cancelled append");

        assert!(!error.is_empty());
        assert_eq!(
            std::fs::read_to_string(&path).expect("read auth file"),
            initial
        );
        assert_eq!(
            storage
                .get("chatgpt-subscription")
                .expect("cached credential")["access"],
            "first-a"
        );
    }

    #[tokio::test]
    async fn a_command_config_key_is_resolved_at_read_time() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage
            .set("anthropic", Some(api_key("!echo resolved-key")))
            .expect("set");
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("resolved-key")
        );
        crate::resolve_config_value::clear_config_value_cache();
    }

    #[tokio::test]
    async fn an_in_memory_store_never_touches_disk_and_serves_the_environment_last() {
        let mut data = AuthStorageData::new();
        data.insert("anthropic".to_owned(), api_key("stored"));
        let storage = AuthStorage::in_memory(data);
        assert!(storage.storage_path().is_none());
        assert_eq!(
            storage.get_api_key("anthropic").await.as_deref(),
            Some("stored")
        );
        assert!(storage.get_api_key("not-a-provider").await.is_none());
    }

    #[test]
    fn a_migration_writes_a_timestamped_backup_before_the_rewrite() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let original =
            "{\n  \"openai-codex\": {\n    \"type\": \"api_key\",\n    \"key\": \"k\"\n  }\n}";
        std::fs::write(&path, original).expect("write");
        let storage = AuthStorage::create(&path);
        assert!(storage.get("chatgpt-subscription").is_some());
        let rewritten = std::fs::read_to_string(&path).expect("read");
        assert!(!rewritten.contains("openai-codex"));
        assert!(rewritten.contains("chatgpt-subscription"));
        let backups: Vec<String> = std::fs::read_dir(tmp.path())
            .expect("read_dir")
            .flatten()
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .filter(|name| name.contains(".backup-"))
            .collect();
        assert_eq!(backups.len(), 1);
        let backup = std::fs::read_to_string(tmp.path().join(&backups[0])).expect("read");
        assert_eq!(backup, original);
        assert!(storage.errors().is_empty());
    }

    #[test]
    fn a_malformed_store_is_reported_and_the_snapshot_stays_empty() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(&path, "{\"anthropic\":{\"type\":\"api_key\",\"key\":").expect("write");
        let storage = AuthStorage::create(&path);
        assert!(storage.get("anthropic").is_none());
        assert_eq!(storage.errors().len(), 1);
        assert!(storage.errors()[0].contains("it is not valid JSON"));
    }

    #[tokio::test]
    async fn a_store_that_is_not_text_is_never_replaced_by_a_login() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let damaged = b"{\"openai\":{\"type\":\"api_key\",\"key\":\"sk-old\xff\"}}";
        std::fs::write(&path, damaged).expect("write");
        let storage = AuthStorage::create(&path);
        assert_eq!(storage.errors().len(), 1);
        let error = storage
            .set("anthropic", Some(api_key("new")))
            .expect_err("refused");
        assert!(error.contains("could not be read"), "{error}");
        assert!(!error.contains("sk-old"), "{error}");
        assert_eq!(std::fs::read(&path).expect("read"), damaged);

        let error = FileAuthStorageBackend::new(&path)
            .with_lock_async(async |_current| Ok(((), Some("{}".to_owned()))))
            .await
            .expect_err("refused");
        assert!(error.contains("could not be read"), "{error}");
        assert_eq!(std::fs::read(&path).expect("read"), damaged);
    }

    #[test]
    fn a_store_that_cannot_be_opened_is_an_error_not_a_missing_one() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json");
        // Reading a folder fails on every platform with something other than NotFound.
        std::fs::create_dir(&path).expect("folder");
        let error = read_auth_file(&path.to_string_lossy()).expect_err("unreadable");
        assert!(error.contains("could not be read"), "{error}");
        assert_eq!(
            read_auth_file(&tmp.path().join("missing").to_string_lossy()),
            Ok(None)
        );
    }

    #[test]
    fn a_malformed_store_keeps_its_bytes_after_a_login() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let malformed = b"{\"openai\":{\"type\":\"api_key\",\"key\":";
        std::fs::write(&path, malformed).expect("write");
        AuthStorage::create(&path)
            .set("anthropic", Some(api_key("new")))
            .expect_err("refused");
        assert_eq!(std::fs::read(&path).expect("read"), malformed);
    }

    #[test]
    fn a_marked_store_keeps_its_credentials_when_another_is_added() {
        let text = "\u{feff}{\"openai\":{\"type\":\"api_key\",\"key\":\"old\"}}";
        for bytes in [
            text.as_bytes().to_vec(),
            text.encode_utf16().flat_map(u16::to_le_bytes).collect(),
            text.encode_utf16().flat_map(u16::to_be_bytes).collect(),
        ] {
            let tmp = tempfile::tempdir().expect("tempdir");
            let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
            std::fs::write(&path, bytes).expect("write");
            let storage = AuthStorage::create(&path);
            assert_eq!(storage.get("openai"), Some(api_key("old")));
            storage.set("anthropic", Some(api_key("new"))).expect("set");
            let saved = std::fs::read_to_string(&path).expect("UTF-8");
            assert_eq!(
                serde_json::from_str::<Value>(&saved).expect("json"),
                json!({"openai": api_key("old"), "anthropic": api_key("new")})
            );
        }
    }

    // The store itself refuses writes through a link (senpi#7815); the file writer keeps one.
    #[cfg(unix)]
    #[test]
    fn writing_an_auth_file_through_a_link_keeps_the_link() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = tempfile::tempdir().expect("tempdir");
        let target = tmp.path().join("dotfiles.json");
        let link = tmp.path().join("auth.json");
        std::os::unix::fs::symlink(&target, &link).expect("symlink");
        write_auth_file(&link.to_string_lossy(), "{}").expect("write");
        assert_eq!(std::fs::read_link(&link).expect("still a link"), target);
        assert_eq!(std::fs::read_to_string(&target).expect("read"), "{}");
        let mode = std::fs::metadata(&target).expect("metadata").permissions();
        assert_eq!(mode.mode() & 0o777, 0o600);
    }

    // senpi `parseStorageContent` reads with `parseAuthDocument`: an entry the read-only validator would refuse
    // does not fail the mutable store or hide its other credentials.
    #[test]
    fn an_entry_of_unknown_shape_does_not_fail_the_store() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(
            &path,
            "{\"x\":{\"type\":\"bogus\"},\"openai\":{\"type\":\"api_key\",\"key\":\"k\"}}",
        )
        .expect("write");
        let storage = AuthStorage::create(&path);
        assert!(storage.errors().is_empty());
        assert!(storage.get("openai").is_some());
    }

    #[test]
    fn drain_errors_returns_recorded_errors_once() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(&path, "[]").expect("write");
        let storage = AuthStorage::create(&path);
        assert_eq!(storage.drain_errors().len(), 1);
        assert!(storage.drain_errors().is_empty());
        assert!(storage.errors().is_empty());
    }

    struct FauxOAuth {
        name: String,
        credential: OAuthCredential,
    }

    #[async_trait::async_trait]
    impl OAuthAuth for FauxOAuth {
        fn name(&self) -> &str {
            &self.name
        }
        async fn login(
            &self,
            _interaction: &ProviderAuthInteraction,
        ) -> anyhow::Result<OAuthCredential> {
            Ok(self.credential.clone())
        }
        async fn refresh(
            &self,
            credential: &OAuthCredential,
            _signal: &AbortSignal,
        ) -> anyhow::Result<OAuthCredential> {
            Ok(credential.clone())
        }
        async fn to_auth(
            &self,
            credential: &OAuthCredential,
        ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
            Ok(maho_ai::auth::types::ModelAuth {
                api_key: Some(credential.access.clone()),
                ..Default::default()
            })
        }
    }

    struct CancelledOAuth;

    #[async_trait::async_trait]
    impl OAuthAuth for CancelledOAuth {
        fn name(&self) -> &str {
            "Cancelled"
        }
        async fn login(
            &self,
            interaction: &ProviderAuthInteraction,
        ) -> anyhow::Result<OAuthCredential> {
            let res = interaction
                .prompt(AuthPrompt {
                    kind: AuthPromptKind::Select {
                        message: "Choose".into(),
                        options: vec![],
                    },
                    signal: None,
                })
                .await?;
            Ok(OAuthCredential::new(res, "r", 1000.0))
        }
        async fn refresh(
            &self,
            credential: &OAuthCredential,
            _signal: &AbortSignal,
        ) -> anyhow::Result<OAuthCredential> {
            Ok(credential.clone())
        }
        async fn to_auth(
            &self,
            credential: &OAuthCredential,
        ) -> anyhow::Result<maho_ai::auth::types::ModelAuth> {
            Ok(maho_ai::auth::types::ModelAuth {
                api_key: Some(credential.access.clone()),
                ..Default::default()
            })
        }
    }

    struct TestCallbacks {
        cancelled: bool,
    }

    impl OAuthLoginCallbacks for TestCallbacks {
        fn on_auth(&self, _info: OAuthAuthInfo) {}
        fn on_device_code(&self, _info: OAuthDeviceCodeInfo) {}
        fn on_prompt(&self, _prompt: OAuthPrompt) -> maho_ai::types::BoxFuture<'_, String> {
            Box::pin(async move { String::new() })
        }
        fn on_select(
            &self,
            _prompt: OAuthSelectPrompt,
        ) -> maho_ai::types::BoxFuture<'_, Option<String>> {
            let cancelled = self.cancelled;
            Box::pin(async move {
                if cancelled {
                    None
                } else {
                    Some("selected".into())
                }
            })
        }
    }

    #[test]
    fn extension_registered_oauth_provider_appears_in_get_oauth_providers() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        let oauth = Arc::new(FauxOAuth {
            name: "Anthropic Subscription (Claude Pro/Max)".into(),
            credential: OAuthCredential::new("a", "r", 123.0),
        });
        storage.register_oauth_provider("anthropic-subscription", oauth);
        let providers = storage.get_oauth_providers().expect("builtin providers");
        assert!(providers.iter().any(|p| p.id == "anthropic-subscription"
            && p.name == "Anthropic Subscription (Claude Pro/Max)"));
    }

    #[tokio::test]
    async fn login_runs_the_extension_oauth_flow_and_stores_the_credential() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let storage = AuthStorage::create(&path);
        let credential = OAuthCredential::new("a", "r", 123.0);
        let oauth = Arc::new(FauxOAuth {
            name: "Anthropic Subscription".into(),
            credential: credential.clone(),
        });
        storage.register_oauth_provider("anthropic-subscription", oauth);
        let callbacks = Arc::new(TestCallbacks { cancelled: false });
        storage
            .login("anthropic-subscription", callbacks)
            .await
            .expect("login");

        let stored = storage.get("anthropic-subscription").expect("stored");
        assert_eq!(stored.get("type").and_then(Value::as_str), Some("oauth"));
        assert_eq!(stored.get("access").and_then(Value::as_str), Some("a"));
        assert_eq!(stored.get("refresh").and_then(Value::as_str), Some("r"));
        assert_eq!(stored.get("expires").and_then(Value::as_f64), Some(123.0));

        // Verify disk file
        let disk_content = std::fs::read_to_string(&path).expect("read");
        let disk_json: Value = serde_json::from_str(&disk_content).expect("json");
        assert_eq!(disk_json["anthropic-subscription"]["type"], "oauth");
        assert_eq!(disk_json["anthropic-subscription"]["access"], "a");
        assert_eq!(disk_json["anthropic-subscription"]["refresh"], "r");
        assert_eq!(disk_json["anthropic-subscription"]["expires"], 123.0);

        // Logout removes it from disk
        storage.logout("anthropic-subscription").expect("logout");
        assert!(storage.get("anthropic-subscription").is_none());
        let disk_after = std::fs::read_to_string(&path).expect("read");
        let disk_after_json: Value = serde_json::from_str(&disk_after).expect("json");
        assert!(
            !disk_after_json
                .as_object()
                .unwrap()
                .contains_key("anthropic-subscription")
        );
    }

    #[test]
    fn unregister_oauth_provider_hides_the_provider_again() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.register_oauth_provider(
            "anthropic-subscription",
            Arc::new(FauxOAuth {
                name: "x".into(),
                credential: OAuthCredential::new("", "", 0.0),
            }),
        );
        storage.unregister_oauth_provider("anthropic-subscription");
        let ids: Vec<String> = storage
            .get_oauth_providers()
            .expect("builtin providers")
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert!(!ids.contains(&"anthropic-subscription".to_string()));
    }

    #[test]
    fn builtin_oauth_providers_come_from_provider_auth_declarations() {
        let providers = AuthStorage::in_memory(AuthStorageData::new())
            .get_oauth_providers()
            .expect("builtin providers");
        // The pinned Anthropic Messages provider declares API-key auth only; subscription OAuth
        // belongs to the separately registered anthropic-subscription extension.
        assert!(!providers.iter().any(|p| p.id == "anthropic"));
        assert!(providers.iter().any(|p| p.id == "radius"));
        assert!(
            providers
                .iter()
                .any(|p| p.id == "devin" && p.name == "Devin")
        );
    }

    #[test]
    fn builtin_providers_still_enumerate_after_dynamic_registration() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.register_oauth_provider(
            "anthropic-subscription",
            Arc::new(FauxOAuth {
                name: "x".into(),
                credential: OAuthCredential::new("", "", 0.0),
            }),
        );
        let ids: Vec<String> = storage
            .get_oauth_providers()
            .expect("builtin providers")
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert!(ids.contains(&"radius".to_string()));
        assert!(ids.contains(&"devin".to_string()));
        assert!(ids.contains(&"anthropic-subscription".to_string()));
    }

    #[cfg(unix)]
    #[tokio::test]
    async fn a_linked_store_refuses_every_write_and_a_sync_set() {
        // senpi#7815: a write to a linked store is refused before anything changes; the owner's bytes, inode
        // and the link itself survive, and reads still serve the owner's credential.
        let dir = tempfile::tempdir().expect("tempdir");
        let owner_dir = dir.path().join("owner");
        let dori_dir = dir.path().join("dori");
        std::fs::create_dir_all(&owner_dir).expect("owner dir");
        std::fs::create_dir_all(&dori_dir).expect("dori dir");
        let owner_auth = owner_dir.join("auth.json");
        std::fs::write(
            &owner_auth,
            "{\"openai\":{\"type\":\"api_key\",\"key\":\"sk-owner\"}}",
        )
        .expect("owner store");
        let dori_auth = dori_dir.join("auth.json");
        std::os::unix::fs::symlink(&owner_auth, &dori_auth).expect("link");
        #[cfg(unix)]
        let before = {
            use std::os::unix::fs::MetadataExt;
            (
                std::fs::read(&owner_auth).expect("owner bytes"),
                std::fs::metadata(&owner_auth).expect("owner stat").ino(),
            )
        };
        let storage = AuthStorage::create(&dori_auth.to_string_lossy());
        let refused = storage
            .set("openai", Some(api_key("sk-dori")))
            .expect_err("linked write refused");
        assert!(crate::linked_sign_in::is_linked_sign_in_refusal(&refused));
        let refused = storage
            .logout("openai")
            .expect_err("linked sign-out refused");
        assert!(crate::linked_sign_in::is_linked_sign_in_refusal(&refused));
        assert_eq!(
            credential_key(&storage.get("openai").expect("owner credential")),
            Some("sk-owner")
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::MetadataExt;
            assert_eq!(
                (
                    std::fs::read(&owner_auth).expect("owner bytes"),
                    std::fs::metadata(&owner_auth).expect("owner stat").ino(),
                ),
                before
            );
            assert!(
                std::fs::symlink_metadata(&dori_auth)
                    .expect("link statted")
                    .file_type()
                    .is_symlink()
            );
        }
    }

    #[tokio::test]
    async fn a_signed_out_registration_is_retained_but_not_listed_or_has() {
        // Given: a ChatGPT registration a sign-out left behind beside a real api key.
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage
            .set(
                "chatgpt-subscription",
                Some(serde_json::json!({
                    "type": "oauth", "access": "", "refresh": "", "expires": 0.0,
                    "signedOut": true
                })),
            )
            .unwrap();
        storage.set("openai", Some(api_key("stored"))).unwrap();

        // Then: the registration is kept for re-login, but it is not a credential the provider has.
        assert!(storage.get("chatgpt-subscription").is_some());
        assert!(!storage.has("chatgpt-subscription"));
        assert!(storage.has("openai"));
        assert_eq!(
            storage.list(),
            vec![("openai".to_owned(), CredentialKind::ApiKey)]
        );

        // When: a new sign-in stores fresh tokens.
        storage
            .set(
                "chatgpt-subscription",
                Some(serde_json::json!({
                    "type": "oauth", "access": "fresh", "refresh": "fresh-refresh",
                    "expires": 4102444800000_i64
                })),
            )
            .unwrap();

        // Then: the provider is a credential again.
        assert!(storage.has("chatgpt-subscription"));
        assert!(
            storage
                .list()
                .contains(&("chatgpt-subscription".to_owned(), CredentialKind::Oauth))
        );
    }

    #[tokio::test]
    async fn logout_removes_stored_credential_and_runtime_key() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.set("anthropic", Some(api_key("stored"))).unwrap();
        storage.set_runtime_api_key("anthropic", "runtime");
        assert!(storage.has("anthropic"));
        assert!(storage.has_runtime_api_key("anthropic"));

        storage.logout("anthropic").unwrap();
        assert!(!storage.has("anthropic"));
        assert!(!storage.has_runtime_api_key("anthropic"));
    }

    #[tokio::test]
    async fn delete_clears_the_runtime_key_and_list_reports_runtime_only_providers() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        storage.set_runtime_api_key("openai", "runtime");
        assert_eq!(
            storage.list(),
            vec![("openai".to_owned(), CredentialKind::ApiKey)]
        );

        storage.delete("openai").unwrap();
        assert!(!storage.has_runtime_api_key("openai"));
        assert!(storage.list().is_empty());
        assert_eq!(
            storage
                .get_api_key("openai")
                .await
                .filter(|key| key == "runtime"),
            None
        );
    }

    #[tokio::test]
    async fn cancelled_login_leaves_auth_json_unchanged() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        let initial_json =
            "{\n  \"existing\": {\n    \"type\": \"api_key\",\n    \"key\": \"k\"\n  }\n}\n";
        std::fs::write(&path, initial_json).unwrap();

        let storage = AuthStorage::create(&path);
        storage.register_oauth_provider("cancelled-prov", Arc::new(CancelledOAuth));
        let callbacks = Arc::new(TestCallbacks { cancelled: true });

        let err = storage
            .login("cancelled-prov", callbacks)
            .await
            .unwrap_err();
        assert!(err.contains("Login cancelled"));

        let content_after = std::fs::read_to_string(&path).unwrap();
        assert_eq!(content_after, initial_json);
        assert!(storage.get("cancelled-prov").is_none());
        assert!(storage.get("existing").is_some());
    }

    #[tokio::test]
    async fn unknown_oauth_provider_returns_error() {
        let storage = AuthStorage::in_memory(AuthStorageData::new());
        let callbacks = Arc::new(TestCallbacks { cancelled: false });
        let err = storage
            .login("unknown-provider-xyz", callbacks)
            .await
            .unwrap_err();
        assert_eq!(err, "Unknown OAuth provider: unknown-provider-xyz");
    }

    #[test]
    fn delete_login_removes_a_credential_stored_only_under_the_legacy_id() {
        // senpi#6644: the conditional delete compares and removes the spelling reads find.
        let mut data = AuthStorageData::new();
        data.insert(
            "openai-codex".to_owned(),
            json!({"type":"api_key","key":"legacy","loginId":"login-1"}),
        );
        let storage = AuthStorage::in_memory(data);

        assert!(
            storage
                .delete_login("chatgpt-subscription", "login-1")
                .expect("delete")
        );
        let raw = storage
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(raw.get("openai-codex").is_none());
        assert!(raw.get("chatgpt-subscription").is_none());
    }

    #[test]
    fn delete_login_removes_both_spellings_when_canonical_and_legacy_coexist() {
        let mut data = AuthStorageData::new();
        data.insert(
            "chatgpt-subscription".to_owned(),
            json!({"type":"api_key","key":"canonical","loginId":"login-1"}),
        );
        data.insert(
            "openai-codex".to_owned(),
            json!({"type":"api_key","key":"legacy","loginId":"login-1"}),
        );
        let storage = AuthStorage::in_memory(data);

        assert!(
            storage
                .delete_login("chatgpt-subscription", "login-1")
                .expect("delete")
        );
        let raw = storage
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        assert!(raw.get("chatgpt-subscription").is_none());
        assert!(raw.get("openai-codex").is_none());
    }

    #[test]
    fn read_latest_skips_an_unchanged_file_and_loads_a_deleted_one() {
        // senpi#6511: a store whose file did not change keeps its snapshot; a removed file is
        // reloaded so the signed-out credentials stop being answered.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json");
        std::fs::write(&path, json!({"openai": api_key("first")}).to_string()).expect("auth");
        let storage = AuthStorage::create(&path.to_string_lossy());
        assert!(storage.get("openai").is_some());
        assert_eq!(
            *storage
                .read_revision
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ReadRevision::Loaded(Some(content_revision(
                &std::fs::read_to_string(&path).expect("read")
            )))
        );

        // Same revision: read_latest leaves the in-memory snapshot alone (a sentinel survives).
        storage
            .data
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert("sentinel".to_owned(), api_key("kept"));
        storage.read_latest();
        assert!(storage.get("sentinel").is_some());

        // Removed file: the next read drops the credential it carried.
        std::fs::remove_file(&path).expect("remove auth");
        storage.read_latest();
        assert!(storage.get("openai").is_none());
        assert!(storage.get("sentinel").is_none());
    }

    #[test]
    fn read_latest_retries_after_a_failed_load() {
        // senpi#6511: a load that failed leaves no revision recorded, so the next reader tries
        // again once the file is readable.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json");
        std::fs::create_dir(&path).expect("unreadable auth path");
        let storage = AuthStorage::create(&path.to_string_lossy());
        assert!(storage.get("openai").is_none());
        assert_eq!(
            *storage
                .read_revision
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner),
            ReadRevision::Unloaded
        );

        std::fs::remove_dir(&path).expect("clear unreadable path");
        std::fs::write(&path, json!({"openai": api_key("recovered")}).to_string()).expect("auth");
        storage.read_latest();
        assert_eq!(storage.get("openai"), Some(api_key("recovered")));
    }

    #[tokio::test]
    async fn modify_acts_on_a_credential_stored_only_under_the_legacy_id_and_keeps_it_under_that_key()
     {
        // Given: a legacy-keyed entry the load seam's key migration leaves alone (it is not an
        // object), written behind the load like an older build leaves it.
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json");
        std::fs::write(&path, json!({"openai-codex": "legacy-value"}).to_string())
            .expect("auth.json");
        let storage = AuthStorage::create(&path.to_string_lossy());

        // When: the write acts on the provider.
        let next = storage
            .modify_credential("chatgpt-subscription", |current| async move {
                assert_eq!(current, Some(json!("legacy-value")));
                Ok(Some(api_key("rotated")))
            })
            .await
            .expect("modify");

        // Then: it is written back under the key it was found under, as the closure saw it.
        assert_eq!(next, Some(api_key("rotated")));
        let stored: Value =
            serde_json::from_str(&std::fs::read_to_string(&path).expect("read auth.json"))
                .expect("json");
        assert!(stored.get("chatgpt-subscription").is_none());
        assert_eq!(stored.get("openai-codex"), Some(&api_key("rotated")));
    }

    #[test]
    fn serialized_data_round_trips_with_key_order_preserved() {
        let mut data = AuthStorageData::new();
        data.insert("z-provider".to_owned(), api_key("z"));
        data.insert("a-provider".to_owned(), api_key("a"));
        let serialized = serialize_auth_data(&data);
        assert!(serialized.starts_with("{\n  \"z-provider\""));
        assert!(serialized.ends_with('\n'));
        assert_eq!(parse_auth_json(&serialized).expect("data"), data);
    }
    #[test]
    #[cfg(windows)]
    fn auth_file_acl_is_exactly_one_ace_for_the_current_user() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        write_auth_file(&path, "{}").expect("write");
        assert_eq!(owner_acl::dacl_summary(&path), (1, true));
        write_auth_file(&path, "{\"a\":1}").expect("rewrite");
        assert_eq!(owner_acl::dacl_summary(&path), (1, true));
    }

    #[test]
    #[cfg(windows)]
    fn auth_file_acl_tightens_a_permissive_existing_file_on_open() {
        let tmp = tempfile::tempdir().expect("tempdir");
        let path = tmp.path().join("auth.json").to_string_lossy().into_owned();
        std::fs::write(&path, "{}").expect("seed");
        let grant = std::process::Command::new("icacls")
            .args([path.as_str(), "/grant", "*S-1-5-32-545:R"])
            .output()
            .expect("icacls");
        assert!(grant.status.success(), "icacls grant Users read");
        assert!(
            owner_acl::dacl_summary(&path).0 > 1,
            "file starts permissive"
        );
        FileAuthStorageBackend::new(&path)
            .with_lock(|_| Ok(((), None)))
            .expect("open");
        assert_eq!(owner_acl::dacl_summary(&path), (1, true));
    }
}
