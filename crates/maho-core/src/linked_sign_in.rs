//! Port of senpi `packages/coding-agent/src/core/linked-sign-in.ts` (v2026.12.6; senpi#7815, senpi#7968).
//!
//! A sign-in store whose `auth.json` is a link to another agent dir's file: an app that runs an engine on the
//! owner's sign-in (the dori.bot desktop links the owner's `~/.omo/agent/auth.json` into a Dori's agent dir). Such a
//! store belongs to its owner. This engine reads it and never writes it: a write would replace the link with a forked
//! copy, and a token exchange would rotate a refresh token the owner still holds.
use std::path::{Component, Path, PathBuf};

/// The machine-readable code of a refused write, refresh or sign-out on a linked store (senpi `ModelsError`
/// `linked_signin`); every refusal message starts with it followed by `:`.
pub const LINKED_SIGN_IN_CODE: &str = "linked_signin";

/// Whether `auth_path` itself is a link (it is never followed); a missing path is not linked.
pub fn is_linked_sign_in_store(auth_path: impl AsRef<Path>) -> bool {
    std::fs::symlink_metadata(auth_path.as_ref())
        .is_ok_and(|metadata| metadata.file_type().is_symlink())
}

/// The agent dir that owns a linked store, by two names: `spelled`, the link's target as written (resolved against the
/// link's own dir, never through further links), which is how the owner's engine spells its agent dir; `resolved`, the
/// directory its `auth.json` really lives in. They differ when a component of the owner's path is itself a link (a
/// symlinked `~/.omo`, macOS `/var`), and anything keyed on the path as spelled, such as the claude CLI's Keychain item
/// (senpi#7968), must use `spelled`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct LinkedSignInOwner {
    pub spelled: PathBuf,
    pub resolved: PathBuf,
}

/// The owner of a linked store; `None` when `auth_path` is not a link or the link is dangling.
pub fn linked_sign_in_owner(auth_path: impl AsRef<Path>) -> Option<LinkedSignInOwner> {
    let auth_path = auth_path.as_ref();
    if !is_linked_sign_in_store(auth_path) {
        return None;
    }
    let target = std::fs::read_link(auth_path).ok()?;
    let real = std::fs::canonicalize(auth_path).ok()?;
    let link_dir = match auth_path.parent() {
        Some(parent) if !parent.as_os_str().is_empty() => parent,
        _ => Path::new("."),
    };
    // Node's `resolve(dirname(link), target)`: an absolute target replaces the base, and `.`/`..` fold lexically.
    let spelled_file = lexical_normalize(&std::path::absolute(link_dir).ok()?.join(target));
    Some(LinkedSignInOwner {
        spelled: spelled_file.parent()?.to_path_buf(),
        resolved: real.parent()?.to_path_buf(),
    })
}

/// `path` with `.` dropped and `..` folded into its parent, without touching the file system.
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                if !normalized.pop() {
                    normalized.push(component);
                }
            }
            Component::Prefix(_) | Component::RootDir | Component::Normal(_) => {
                normalized.push(component)
            }
        }
    }
    normalized
}

/// A write, token exchange or sign-out on a linked sign-in store, refused before anything was changed or exchanged.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error(
    "linked_signin: {auth_path} is another account's sign-in shared with this engine; sign in or out where it belongs"
)]
pub struct LinkedSignInError {
    pub auth_path: String,
}

impl LinkedSignInError {
    pub fn new(auth_path: impl Into<String>) -> Self {
        Self {
            auth_path: auth_path.into(),
        }
    }

    pub fn code(&self) -> &'static str {
        LINKED_SIGN_IN_CODE
    }
}

/// Whether an error message is a linked-store refusal (the string errors of the auth store carry no type).
pub fn is_linked_sign_in_refusal(message: &str) -> bool {
    message
        .strip_prefix(LINKED_SIGN_IN_CODE)
        .is_some_and(|rest| rest.starts_with(':'))
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;

    #[test]
    fn an_owned_or_missing_store_is_not_linked() {
        let root = tempfile::tempdir().expect("temp");
        let auth = root.path().join("auth.json");
        assert!(!is_linked_sign_in_store(&auth));
        std::fs::write(&auth, "{}").expect("auth");
        assert!(!is_linked_sign_in_store(&auth));
        assert_eq!(linked_sign_in_owner(&auth), None);
    }

    #[test]
    fn a_linked_store_names_its_owner_as_spelled_and_as_resolved() {
        let temp = tempfile::tempdir().expect("temp");
        let root = std::fs::canonicalize(temp.path()).expect("real");
        let real_owner = root.join("real-home").join("owner-agent");
        std::fs::create_dir_all(&real_owner).expect("owner");
        std::fs::write(real_owner.join("auth.json"), "{}").expect("auth");
        std::os::unix::fs::symlink(root.join("real-home"), root.join("home")).expect("home link");
        let dori = root.join("dori-agent");
        std::fs::create_dir(&dori).expect("dori");
        std::os::unix::fs::symlink(
            root.join("home").join("owner-agent").join("auth.json"),
            dori.join("auth.json"),
        )
        .expect("store link");

        let owner = linked_sign_in_owner(dori.join("auth.json")).expect("linked");
        assert!(is_linked_sign_in_store(dori.join("auth.json")));
        assert_eq!(owner.spelled, root.join("home").join("owner-agent"));
        assert_eq!(owner.resolved, real_owner);
    }

    #[test]
    fn a_relative_link_resolves_against_its_own_dir_and_a_dangling_one_has_no_owner() {
        let temp = tempfile::tempdir().expect("temp");
        let root = std::fs::canonicalize(temp.path()).expect("real");
        let owner = root.join("owner");
        let dori = root.join("dori");
        std::fs::create_dir(&owner).expect("owner");
        std::fs::create_dir(&dori).expect("dori");
        std::fs::write(owner.join("auth.json"), "{}").expect("auth");
        std::os::unix::fs::symlink("../owner/./auth.json", dori.join("auth.json")).expect("link");
        let found = linked_sign_in_owner(dori.join("auth.json")).expect("linked");
        assert_eq!(found.spelled, owner);
        assert_eq!(found.resolved, owner);

        std::fs::remove_file(owner.join("auth.json")).expect("dangle");
        assert!(is_linked_sign_in_store(dori.join("auth.json")));
        assert_eq!(linked_sign_in_owner(dori.join("auth.json")), None);
    }

    #[test]
    fn a_refusal_carries_the_linked_signin_code() {
        let error = LinkedSignInError::new("/dori/auth.json");
        assert_eq!(error.code(), "linked_signin");
        assert!(is_linked_sign_in_refusal(&error.to_string()));
        assert!(!is_linked_sign_in_refusal("linked_signing: other"));
    }
}
