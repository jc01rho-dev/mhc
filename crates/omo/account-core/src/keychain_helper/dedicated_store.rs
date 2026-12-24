//! omo packages/account-core/src/keychain-helper/dedicated-store.ts: OmO's own keychain for a Mac
//! whose login keychain stays locked (#13116, opt-in, design r2).
//!
//! The helper owns the files; this side only reads whether the store is active, from the same
//! password-database home the helper uses.

use std::path::PathBuf;

use super::client::HelperReply;

/// "Library/Application Support/OmO/credential-keychain" under the user's home.
const DEDICATED_STORE_DIRECTORY: [&str; 3] = ["Library", "Application Support", "OmO"];
const DEDICATED_STORE_LEAF: &str = "credential-keychain";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DedicatedStoreState {
    Absent,
    Inactive,
    Active,
    /// The folder or its marker cannot be checked (#17315): it is OmO's keychain, refused by name.
    Unreadable,
}

/// The user's home directory, as upstream's `userInfo().homedir` answers it.
#[must_use]
pub fn account_home_directory() -> String {
    std::env::var("HOME").unwrap_or_default()
}

/// `join(home, "Library", "Application Support", "OmO", "credential-keychain")`.
#[must_use]
pub fn dedicated_store_root(home: &str) -> PathBuf {
    let mut path = PathBuf::from(home);
    for part in DEDICATED_STORE_DIRECTORY {
        path.push(part);
    }
    path.push(DEDICATED_STORE_LEAF);
    path
}

/// Only "not found" permits the login keychain: the folder is absent or the `active` marker is
/// missing. Any other error on either path leaves ownership uncertain (#17315).
#[must_use]
pub fn dedicated_store_state(home: &str) -> DedicatedStoreState {
    let root = dedicated_store_root(home);
    let missing = |error: std::io::Error, state| {
        if error.kind() == std::io::ErrorKind::NotFound {
            state
        } else {
            DedicatedStoreState::Unreadable
        }
    };
    match root.symlink_metadata() {
        Ok(info) if info.is_dir() => {}
        // A link or a file is not the helper's folder, and a lookup through it may answer "not
        // found" for a marker that was never checked.
        Ok(_) => return DedicatedStoreState::Unreadable,
        Err(error) => return missing(error, DedicatedStoreState::Absent),
    }
    match root.join("active").symlink_metadata() {
        Ok(_) => DedicatedStoreState::Active,
        Err(error) => missing(error, DedicatedStoreState::Inactive),
    }
}

fn folder_refusal(home: &str, reason: &str) -> String {
    format!(
        "OmO's own keychain at {} {reason}. omo never repairs it or falls back to the login keychain. Check ownership and restore owner-only permissions (chmod 700 on the folder, 600 on files).",
        dedicated_store_root(home).display()
    )
}

/// What an unreadable store says on every account surface: the folder, the fix, and that nothing
/// falls back.
#[must_use]
pub fn dedicated_store_unreadable(home: &str) -> String {
    format!(
        "{} Retry. If still damaged, run omo account store disable --discard and sign in again.",
        folder_refusal(
            home,
            "cannot be read; sign-in status is unknown and nothing was changed"
        )
    )
}

fn refusal_message(reason: &str) -> Option<&'static str> {
    Some(match reason {
        "store-required" => {
            "OmO's own keychain was turned on while this command was running. Run the command again; if this keeps happening, update omo and the OmO desktop app."
        }
        "store-inactive" => {
            "OmO's own keychain was turned off while omo was using it. Run the command again."
        }
        "home" => {
            "OmO's own keychain is used only when HOME is the home directory the user database lists for your account. Run omo without changing HOME, or check that your account has a home directory."
        }
        "active" => "OmO's own keychain is still active. Run omo account store disable first.",
        "not-empty" => {
            "OmO's own keychain still holds a sign-in. Run omo account store disable to move it back, or omo logout first."
        }
        _ => return None,
    })
}

/// A refusal from the dedicated store, or an older helper refusing the store field (it predates
/// #13116), as the one sentence the user acts on; `None` for any other reply.
#[must_use]
pub fn dedicated_store_refusal(reply: &HelperReply, home: &str) -> Option<String> {
    if reply.error == Some(super::client::HelperError::Refused)
        && reply.reason.as_deref() == Some("unknown-key")
    {
        return Some(
            "OmO's keychain helper on this Mac is older than this omo and cannot use OmO's own keychain. Update omo, then try again.".to_string(),
        );
    }
    if reply.error != Some(super::client::HelperError::StoreRefused) {
        return None;
    }
    let reason = reply.reason.as_deref().unwrap_or("unknown");
    Some(refusal_message(reason).map_or_else(
        || folder_refusal(home, &format!("was refused ({reason})")),
        str::to_string,
    ))
}
