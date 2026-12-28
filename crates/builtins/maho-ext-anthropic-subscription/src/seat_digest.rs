use maho_core::install_salt::install_salt;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};

const SALT_FILE: &str = "anthropic-subscription/seat-digest-salt";

/// HMAC-SHA256 with a persisted, private install key; only eight hex digits escape.
pub fn seat_digest(account_name: &str, agent_dir: Option<&Path>) -> String {
    let default_dir;
    let directory = match agent_dir {
        Some(directory) => directory,
        None => {
            default_dir = PathBuf::from(maho_core::config::get_agent_dir());
            &default_dir
        }
    };
    let salt = install_salt(directory, SALT_FILE);
    let mut inner_pad = [0x36; 64];
    let mut outer_pad = [0x5c; 64];
    for (index, byte) in salt.iter().enumerate() {
        inner_pad[index] ^= byte;
        outer_pad[index] ^= byte;
    }
    let mut inner = Sha256::new();
    inner.update(inner_pad);
    inner.update(account_name.as_bytes());
    let mut outer = Sha256::new();
    outer.update(outer_pad);
    outer.update(inner.finalize());
    format!("{:x}", outer.finalize())[..8].to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    #[test]
    fn digest_is_stable_private_and_install_scoped() {
        let a = tempfile::tempdir().expect("directory");
        let b = tempfile::tempdir().expect("directory");
        let digest = seat_digest("person@example.com", Some(a.path()));
        assert_eq!(digest.len(), 8);
        assert!(digest.bytes().all(|byte| byte.is_ascii_hexdigit()));
        assert_eq!(digest, seat_digest("person@example.com", Some(a.path())));
        assert_ne!(digest, seat_digest("other", Some(a.path())));
        assert_ne!(digest, seat_digest("person@example.com", Some(b.path())));
        assert_eq!(fs::read(a.path().join(SALT_FILE)).expect("salt").len(), 32);
    }
    #[test]
    fn hmac_matches_known_key() {
        let directory = tempfile::tempdir().expect("directory");
        let path = directory.path().join(SALT_FILE);
        fs::create_dir_all(path.parent().expect("parent")).expect("parent");
        fs::write(path, [0u8; 32]).expect("salt");
        // HMAC-SHA256(key=32 zero bytes, message="test").
        assert_eq!(seat_digest("test", Some(directory.path())), "43b0cef9");
    }
}
