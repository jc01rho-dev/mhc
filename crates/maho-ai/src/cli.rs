//! Port of senpi packages/ai/src/cli.ts: the `pi-ai` OAuth login CLI (`login`, `list`, `help`).
//!
//! senpi derives `PROVIDERS` from `builtinProviders()` filtered to providers with `auth.oauth`; the
//! native providers do not carry an auth field, so the same set is `builtin_providers()` filtered to
//! the ids `load_builtin_oauth` can load (`BUILTIN_OAUTH_PROVIDERS`), keeping registry order and the
//! provider display names.

use crate::auth::oauth::load::{BUILTIN_OAUTH_PROVIDERS, load_builtin_oauth};
use crate::auth::types::{
    AuthEvent, AuthInteraction, AuthPrompt, AuthPromptKind, Credential, ProviderAuthInteraction,
};
use crate::utils::abort::{AbortController, AbortSignal};
use async_trait::async_trait;
use serde_json::{Map, Value};
use std::io::Write;
use std::sync::Arc;

const AUTH_FILE: &str = "auth.json";

struct CliProvider {
    id: String,
    name: String,
}

fn providers() -> Result<Vec<CliProvider>, crate::models::ModelsError> {
    Ok(crate::providers::all::builtin_providers()?
        .into_iter()
        .filter(|provider| {
            BUILTIN_OAUTH_PROVIDERS
                .iter()
                .any(|(id, _)| *id == provider.id())
        })
        .map(|provider| CliProvider {
            id: provider.id().to_owned(),
            name: provider.name().to_owned(),
        })
        .collect())
}

async fn prompt(question: String) -> anyhow::Result<String> {
    print!("{question}");
    std::io::stdout().flush()?;
    let line = tokio::task::spawn_blocking(|| {
        let mut line = String::new();
        std::io::stdin().read_line(&mut line).map(|_| line)
    })
    .await??;
    Ok(line.trim_end_matches(['\r', '\n']).to_owned())
}

/// JS `Number.parseInt(value, 10)`: leading whitespace, optional sign, then leading digits.
fn parse_int(value: &str) -> Option<i64> {
    let trimmed = value.trim_start();
    let (sign, rest) = match trimmed.strip_prefix('-') {
        Some(rest) => (-1, rest),
        None => (1, trimmed.strip_prefix('+').unwrap_or(trimmed)),
    };
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    digits.parse::<i64>().ok().map(|n| sign * n)
}

fn selection_index(answer: &str, len: usize) -> Option<usize> {
    let index = parse_int(answer)? - 1;
    usize::try_from(index).ok().filter(|index| *index < len)
}

/// The stored credentials, empty when there is no file. A file that cannot be read or parsed is an
/// error: taken for an empty one, the next save would replace it.
fn load_auth(path: &std::path::Path) -> anyhow::Result<Map<String, Value>> {
    let raw = match maho_support::read_text(path) {
        Ok(raw) => raw,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(Map::new()),
        Err(error) => anyhow::bail!("Could not read {}: {error}", path.display()),
    };
    serde_json::from_str(&raw)
        .map_err(|_| anyhow::anyhow!("{} is not a JSON object", path.display()))
}

fn save_auth(auth: &Map<String, Value>) -> anyhow::Result<()> {
    std::fs::write(AUTH_FILE, serde_json::to_string_pretty(auth)?)?;
    Ok(())
}

/// The installation id stored at `path` when it is a v4 UUID.
fn read_device_id(path: &std::path::Path) -> Option<String> {
    let id = std::fs::read_to_string(path).ok()?.trim().to_owned();
    let uuid = uuid::Uuid::parse_str(&id).ok()?;
    (id.len() == 36 && uuid.get_version_num() == 4 && uuid.get_variant() == uuid::Variant::RFC4122)
        .then_some(id)
}

/// The CLI's installation id under `directory`, created on first use. Everything after the first look runs under an
/// exclusive lock on `device-id.lock`, so concurrent first runs and concurrent repairs of a corrupt id take turns:
/// whoever holds the lock reads again, and publishes only if there is still no valid id (where locks are not supported
/// a missing id is still linked in atomically, but a corrupt one is left alone and the call fails). A new id is written whole to
/// a private temp file and then published, so no reader ever sees a half-written file: linked into place when no
/// file exists, renamed over a file that is not a v4 UUID so a corrupt id is repaired instead of kept.
pub fn get_or_create_device_id_in(directory: &std::path::Path) -> anyhow::Result<String> {
    std::fs::create_dir_all(directory)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = std::fs::set_permissions(directory, std::fs::Permissions::from_mode(0o700));
    }
    let path = directory.join("device-id");
    if let Some(existing) = read_device_id(&path) {
        return Ok(existing);
    }
    let mut lock_options = std::fs::OpenOptions::new();
    lock_options.write(true).create(true).truncate(false);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        lock_options.mode(0o600);
    }
    let lock_file = lock_options.open(directory.join("device-id.lock"))?;
    // A file system without locks (`Unsupported`) cannot take turns: linking a first id in is still atomic there, but
    // replacing a corrupt one is not, so that repair is refused below rather than risk overwriting a returned id.
    let locked = match lock_file.lock() {
        Ok(()) => true,
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => false,
        Err(error) => return Err(error.into()),
    };
    // The lock is released when `lock_file` drops, after the id is published and read back.
    if let Some(existing) = read_device_id(&path) {
        return Ok(existing);
    }
    let temp = directory.join(format!(
        "device-id.{}.{}.tmp",
        std::process::id(),
        uuid::Uuid::new_v4()
    ));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        opts.mode(0o600);
    }
    let written = opts
        .open(&temp)
        .and_then(|mut file| file.write_all(uuid::Uuid::new_v4().to_string().as_bytes()));
    if let Err(error) = written {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    let published = if path.exists() {
        if locked {
            std::fs::rename(&temp, &path)
        } else {
            let _ = std::fs::remove_file(&temp);
            return Err(anyhow::anyhow!(
                "Cannot repair the corrupt device id at {} without file locking",
                path.display()
            ));
        }
    } else {
        match std::fs::hard_link(&temp, &path) {
            Err(error) if error.kind() != std::io::ErrorKind::AlreadyExists => Err(error),
            _ => Ok(()),
        }
    };
    let _ = std::fs::remove_file(&temp);
    published?;
    let id = read_device_id(&path)
        .ok_or_else(|| anyhow::anyhow!("Could not create a device id at {}", path.display()));
    drop(lock_file);
    id
}

fn get_or_create_device_id() -> anyhow::Result<String> {
    let home = std::env::var_os("HOME")
        .or_else(|| std::env::var_os("USERPROFILE"))
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|| std::path::PathBuf::from("."));
    get_or_create_device_id_in(&home.join(".senpi").join("ai"))
}

struct CliInteraction;

#[async_trait]
impl AuthInteraction for CliInteraction {
    fn signal(&self) -> Option<AbortSignal> {
        None
    }

    async fn prompt(&self, auth_prompt: AuthPrompt) -> anyhow::Result<String> {
        match auth_prompt.kind {
            AuthPromptKind::Select { message, options } => {
                println!("\n{message}");
                for (index, option) in options.iter().enumerate() {
                    println!("  {}. {}", index + 1, option.label);
                }
                let answer = prompt(format!("Enter number (1-{}): ", options.len())).await?;
                let index = selection_index(&answer, options.len())
                    .ok_or_else(|| anyhow::anyhow!("Invalid selection"))?;
                Ok(options[index].id.clone())
            }
            AuthPromptKind::Text {
                message,
                placeholder,
            }
            | AuthPromptKind::Secret {
                message,
                placeholder,
            }
            | AuthPromptKind::ManualCode {
                message,
                placeholder,
            } => {
                let suffix = placeholder
                    .map(|placeholder| format!(" ({placeholder})"))
                    .unwrap_or_default();
                prompt(format!("{message}{suffix}: ")).await
            }
        }
    }

    fn notify(&self, event: AuthEvent) {
        match event {
            AuthEvent::AuthUrl { url, instructions } => {
                println!("\nOpen this URL in your browser:\n{url}");
                if let Some(instructions) = instructions.filter(|i| !i.is_empty()) {
                    println!("{instructions}");
                }
            }
            AuthEvent::DeviceCode {
                user_code,
                verification_uri,
                ..
            } => {
                println!("\nOpen this URL in your browser:\n{verification_uri}");
                println!("Enter code: {user_code}");
            }
            AuthEvent::Info { message, .. } | AuthEvent::Progress { message } => {
                println!("{message}")
            }
        }
    }
}

async fn login(provider_id: &str) -> anyhow::Result<()> {
    let oauth = load_builtin_oauth(provider_id)
        .await?
        .ok_or_else(|| anyhow::anyhow!("Unknown provider: {provider_id}"))?;
    // Before the sign-in, whose result could not be saved over a damaged file.
    load_auth(std::path::Path::new(AUTH_FILE))?;
    let mut interaction =
        ProviderAuthInteraction::new(AbortController::new().signal(), Arc::new(CliInteraction));
    if let Ok(device_id) = get_or_create_device_id() {
        interaction = interaction.with_device_id(device_id);
    }
    let credential = oauth.login(&interaction).await?;
    let mut auth = load_auth(std::path::Path::new(AUTH_FILE))?;
    auth.insert(
        provider_id.to_owned(),
        serde_json::to_value(Credential::OAuth(credential))?,
    );
    save_auth(&auth)?;
    println!("\nCredentials saved to {AUTH_FILE}");
    Ok(())
}

fn usage(providers: &[CliProvider]) -> String {
    let provider_list = providers
        .iter()
        .map(|provider| format!("  {:<20} {}", provider.id, provider.name))
        .collect::<Vec<_>>()
        .join("\n");
    format!(
        "Usage: npx @earendil-works/pi-ai <command> [provider]\n\nCommands:\n  login [provider]  Login to an OAuth provider\n  list              List available providers\n\nProviders:\n{provider_list}"
    )
}

pub async fn main(args: &[String]) -> anyhow::Result<()> {
    let providers = providers()?;
    let command = args.first().map(String::as_str);
    match command {
        None | Some("help" | "--help" | "-h") => {
            println!("{}", usage(&providers));
            Ok(())
        }
        Some("list") => {
            for provider in &providers {
                println!("{:<20} {}", provider.id, provider.name);
            }
            Ok(())
        }
        Some("login") => {
            let mut provider_id = args.get(1).cloned();
            if provider_id.is_none() {
                for (index, provider) in providers.iter().enumerate() {
                    println!("  {}. {}", index + 1, provider.name);
                }
                let answer = prompt(format!("Enter number (1-{}): ", providers.len())).await?;
                provider_id = selection_index(&answer, providers.len())
                    .map(|index| providers[index].id.clone());
            }
            let provider_id =
                provider_id.filter(|id| providers.iter().any(|provider| &provider.id == id));
            let Some(provider_id) = provider_id else {
                return Err(anyhow::anyhow!(
                    "Unknown provider: {}",
                    args.get(1).map(String::as_str).unwrap_or("")
                ));
            };
            login(&provider_id).await
        }
        Some(command) => Err(anyhow::anyhow!("Unknown command: {command}")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_missing_auth_file_is_an_empty_one() {
        let dir = tempfile::tempdir().expect("tempdir");
        let path = dir.path().join("auth.json");
        assert!(load_auth(&path).expect("missing").is_empty());
        for damaged in [b"{\"a\":\"\xff\"}".as_slice(), b"{\"a\":", b"[]"] {
            std::fs::write(&path, damaged).expect("write");
            load_auth(&path).expect_err("damaged");
        }
        let utf16 = |mark: [u8; 2], unit: fn(u16) -> [u8; 2]| -> Vec<u8> {
            let units = "{\"a\":1}".encode_utf16().flat_map(unit);
            mark.into_iter().chain(units).collect()
        };
        for text in [
            b"{\"a\":1}".to_vec(),
            b"\xef\xbb\xbf{\"a\":1}".to_vec(),
            utf16([0xFF, 0xFE], u16::to_le_bytes),
            utf16([0xFE, 0xFF], u16::to_be_bytes),
        ] {
            std::fs::write(&path, &text).expect("write");
            let auth = load_auth(&path).expect("read");
            assert_eq!(auth.get("a"), Some(&Value::from(1)), "{text:?}");
        }
    }

    #[test]
    fn selection_follows_js_parse_int_and_rejects_out_of_range() {
        assert_eq!(selection_index("2", 3), Some(1));
        assert_eq!(selection_index(" 3abc", 3), Some(2));
        assert_eq!(selection_index("0", 3), None);
        assert_eq!(selection_index("4", 3), None);
        assert_eq!(selection_index("x", 3), None);
    }

    #[test]
    fn lists_only_oauth_capable_builtin_providers() {
        let ids: Vec<String> = providers()
            .expect("providers")
            .into_iter()
            .map(|provider| provider.id)
            .collect();
        assert!(ids.iter().all(|id| {
            BUILTIN_OAUTH_PROVIDERS
                .iter()
                .any(|(oauth_id, _)| oauth_id == id)
        }));
        assert!(!ids.iter().any(|id| id == "anthropic"));
        assert!(ids.iter().any(|id| id == "chatgpt-subscription"));
    }

    #[test]
    fn persists_and_reuses_installation_device_id() {
        let dir = std::env::temp_dir().join(format!("maho-ai-device-id-{}", uuid::Uuid::new_v4()));
        let first = get_or_create_device_id_in(&dir).expect("create device id");
        let second = get_or_create_device_id_in(&dir).expect("reuse device id");
        assert_eq!(first, second);
        assert_eq!(first.len(), 36);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// senpi#5107: a corrupt id is repaired rather than kept, and publishing leaves no temp file behind.
    #[test]
    fn a_corrupt_installation_device_id_is_repaired_and_leaves_no_temp_file() {
        let dir = std::env::temp_dir().join(format!("maho-ai-device-id-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("dir");
        for corrupt in ["", "not-a-uuid", "00000000-0000-1000-8000-000000000000"] {
            std::fs::write(dir.join("device-id"), corrupt).expect("corrupt");
            let repaired = get_or_create_device_id_in(&dir).expect("repair");
            assert_eq!(repaired.len(), 36, "{corrupt:?}");
            assert_eq!(get_or_create_device_id_in(&dir).expect("stable"), repaired);
            let leftovers = std::fs::read_dir(&dir)
                .expect("read dir")
                .filter_map(Result::ok)
                .filter(|entry| entry.file_name().to_string_lossy().ends_with(".tmp"))
                .count();
            assert_eq!(leftovers, 0);
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Concurrent first runs and concurrent repairs of a corrupt id all return the id that ends up on disk: the
    /// publish is serialized by the lock, so nobody's answer is overwritten afterwards.
    #[test]
    fn concurrent_first_runs_and_repairs_agree_on_the_published_device_id() {
        for corrupt in [None, Some("not-a-uuid")] {
            let dir =
                std::env::temp_dir().join(format!("maho-ai-device-id-{}", uuid::Uuid::new_v4()));
            std::fs::create_dir_all(&dir).expect("dir");
            if let Some(text) = corrupt {
                std::fs::write(dir.join("device-id"), text).expect("corrupt");
            }
            let start = std::sync::Arc::new(std::sync::Barrier::new(8));
            let handles: Vec<_> = (0..8)
                .map(|_| {
                    let (dir, start) = (dir.clone(), start.clone());
                    std::thread::spawn(move || {
                        start.wait();
                        get_or_create_device_id_in(&dir).expect("device id")
                    })
                })
                .collect();
            let ids: Vec<String> = handles
                .into_iter()
                .map(|handle| handle.join().expect("join"))
                .collect();
            let on_disk = read_device_id(&dir.join("device-id")).expect("published id");
            assert!(
                ids.iter().all(|id| *id == on_disk),
                "{corrupt:?}: {ids:?} vs {on_disk}"
            );
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
