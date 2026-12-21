//! omo `packages/account-core/src/signed-out-marker.ts`: the non-secret marker `omo logout`
//! leaves next to the account state (#11434). An OS store that reads empty while it is not
//! ready looks exactly like a removed item, so only the marker says the sign-out was
//! deliberate.

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};

use chrono::{SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SignedOutMarker {
    pub device: Option<String>,
    pub at: String,
}

pub fn signed_out_marker_path(home: &str, credential: &str) -> PathBuf {
    crate::account_home::omo_home_in(home)
        .join("account-state")
        .join(format!("{credential}.signed-out.json"))
}

/// A marker that is missing, unreadable, not JSON or the wrong shape counts as no marker:
/// the caller then answers exit 4, the non-destructive code, and `show` keeps working.
pub fn read_signed_out_marker(path: &Path) -> Option<SignedOutMarker> {
    let text = fs::read_to_string(path).ok()?;
    let value: serde_json::Value = serde_json::from_str(&text).ok()?;
    let object = value.as_object()?;
    let device = match object.get("device")? {
        serde_json::Value::Null => None,
        serde_json::Value::String(device) => Some(device.clone()),
        _ => return None,
    };
    let at = object.get("at")?.as_str()?.to_owned();
    Some(SignedOutMarker { device, at })
}

pub fn write_signed_out_marker(path: &Path, device: Option<&str>) -> std::io::Result<()> {
    if let Some(parent) = path.parent().filter(|p| !p.as_os_str().is_empty()) {
        create_private_dir(parent)?;
    }
    let marker = SignedOutMarker {
        device: device.map(str::to_owned),
        at: Utc::now().to_rfc3339_opts(SecondsFormat::Millis, true),
    };
    let mut nonce = [0u8; 8];
    getrandom::fill(&mut nonce).map_err(std::io::Error::other)?;
    let suffix: String = nonce.iter().map(|b| format!("{b:02x}")).collect();
    let mut staging = path.as_os_str().to_owned();
    staging.push(format!(".{}.{suffix}.tmp", std::process::id()));
    let staging = PathBuf::from(staging);
    let written = open_private_file(&staging)
        .and_then(|mut file| file.write_all(serde_json::to_string(&marker)?.as_bytes()))
        .and_then(|()| fs::rename(&staging, path));
    if written.is_err() {
        let _ = fs::remove_file(&staging);
    }
    written
}

pub fn clear_signed_out_marker(path: &Path) -> std::io::Result<()> {
    match fs::remove_file(path) {
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        other => other,
    }
}

fn create_private_dir(directory: &Path) -> std::io::Result<()> {
    let mut builder = fs::DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::DirBuilderExt;
        builder.mode(0o700);
    }
    builder.create(directory)
}

fn open_private_file(path: &Path) -> std::io::Result<fs::File> {
    let mut options = fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    options.open(path)
}
