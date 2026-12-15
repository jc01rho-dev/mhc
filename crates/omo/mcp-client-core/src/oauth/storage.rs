use super::{
    error::OAuthError,
    storage_index::{delete_token_index_entry, read_token_index, save_token_index_entry},
};
use maho_ext_mcp::auth::token_store::{McpStoredAuth, McpTokenStore};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    fs,
    io::Write,
    path::{Path, PathBuf},
};

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ClientCredentials {
    pub client_id: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_secret: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
}

#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OAuthTokenData {
    pub access_token: String,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub refresh_token: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub expires_at: Option<f64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scope: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub issuer: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub client_info: Option<ClientCredentials>,
    #[serde(flatten)]
    pub extra: BTreeMap<String, Value>,
}

pub type TokensByKey = BTreeMap<String, OAuthTokenData>;

#[derive(Clone)]
pub struct OmoTokenStore {
    config_dir: PathBuf,
    server_host: String,
    resource: String,
}

impl OmoTokenStore {
    pub fn new(config_dir: &Path, server_host: &str, resource: &str) -> Self {
        Self {
            config_dir: config_dir.to_owned(),
            server_host: server_host.to_owned(),
            resource: resource.to_owned(),
        }
    }

    pub fn directory(&self) -> PathBuf {
        self.config_dir.join("mcp-oauth")
    }

    pub fn key(&self) -> String {
        build_key(&self.server_host, &self.resource)
    }

    pub fn hash(&self) -> String {
        let digest = format!("{:x}", Sha256::digest(self.key().as_bytes()));
        digest[..32].to_owned()
    }

    pub fn token_path(&self) -> PathBuf {
        self.directory().join(format!("{}.json", self.hash()))
    }

    pub fn load(&self) -> Result<Option<OAuthTokenData>, OAuthError> {
        match read_json(&self.token_path())? {
            Some(token) => Ok(Some(token)),
            None => Ok(self.read_legacy()?.remove(&self.key())),
        }
    }

    pub fn save(&self, token: &OAuthTokenData) -> Result<(), OAuthError> {
        fs::create_dir_all(self.directory())?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(self.directory(), fs::Permissions::from_mode(0o700))?;
        }
        atomic_json(&self.token_path(), token)?;
        save_token_index_entry(&self.directory(), &self.hash(), &self.key())
    }

    pub fn delete(&self) -> Result<(), OAuthError> {
        // Read and validate the legacy store first: a corrupt file must fail before anything is
        // removed, so a delete never leaves the two stores half applied.
        let mut legacy = self.read_legacy()?;
        remove_file(&self.token_path())?;
        delete_token_index_entry(&self.directory(), &self.hash())?;
        if legacy.remove(&self.key()).is_some() {
            let path = self.config_dir.join("mcp-oauth.json");
            if legacy.is_empty() {
                remove_file(&path)?;
            } else {
                atomic_json(&path, &legacy)?;
            }
        }
        Ok(())
    }

    pub fn list_all(&self) -> Result<TokensByKey, OAuthError> {
        let mut tokens = self.read_legacy()?;
        let directory = self.directory();
        let index = read_token_index(&directory)?;
        let entries = match fs::read_dir(&directory) {
            Ok(entries) => entries,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(tokens),
            Err(error) => return Err(error.into()),
        };
        for entry in entries {
            let entry = entry?;
            let path = entry.path();
            if !entry.file_type()?.is_file()
                || path.extension().and_then(|value| value.to_str()) != Some("json")
                || entry.file_name() == "index.json"
            {
                continue;
            }
            let Some(hash) = path.file_stem().and_then(|value| value.to_str()) else {
                continue;
            };
            // Listing stays available when one record is corrupt; `load` still reports it.
            if let Some(token) = read_json(&path).ok().flatten() {
                tokens.insert(
                    index.get(hash).cloned().unwrap_or_else(|| hash.into()),
                    token,
                );
            }
        }
        Ok(tokens)
    }

    pub fn list_by_host(&self) -> Result<TokensByKey, OAuthError> {
        let prefix = format!("{}/", normalize_host(&self.server_host));
        let mut tokens = self.list_all()?;
        tokens.retain(|key, _| key.starts_with(&prefix));
        if let Some(token) = self.load()? {
            tokens.insert(self.key(), token);
        }
        Ok(tokens)
    }

    fn read_legacy(&self) -> Result<TokensByKey, OAuthError> {
        Ok(read_json(&self.config_dir.join("mcp-oauth.json"))?.unwrap_or_default())
    }
}

pub fn import_omo_token(
    source: &OmoTokenStore,
    destination: &McpTokenStore,
) -> Result<bool, OAuthError> {
    let Some(token) = source.load()? else {
        return Ok(false);
    };
    let mut extra = token.extra.clone();
    if let Some(scope) = &token.scope {
        extra.insert("scope".into(), Value::String(scope.clone()));
    }
    let client_info = token.client_info.as_ref().map(|client| {
        let mut value = json!({"client_id": &client.client_id});
        if let Some(secret) = &client.client_secret {
            value["client_secret"] = Value::String(secret.clone());
        }
        if let Some(issuer) = &client.issuer {
            value["issuer"] = Value::String(issuer.clone());
        }
        value
    });
    let record = McpStoredAuth {
        access_token: Some(token.access_token),
        refresh_token: token.refresh_token,
        client_info,
        code_verifier: None,
        authorization_flow: None,
        pending_client_info: None,
        resource: None,
        // An imported token never carries a sign-in's authorization resource: none is in flight.
        authorization_resource: None,
        expires_at: token.expires_at.map(|seconds| seconds * 1000.0),
        // The original store records only the absolute expiry, so the lifetime the refresh leeway is derived from
        // (senpi#7859) is unknown for an imported token: it gets the unknown-lifetime leeway.
        obtained_at: None,
        issuer: token.issuer,
        extra,
    };
    destination
        .with_lock(|store| {
            if store.read()?.is_some() {
                return Ok(false);
            }
            store.write_unlocked(Some(&record))?;
            Ok(true)
        })
        .map_err(OAuthError::from)
}

fn build_key(server_host: &str, resource: &str) -> String {
    format!(
        "{}/{}",
        normalize_host(server_host),
        resource.trim_start_matches('/')
    )
}

fn normalize_host(server_host: &str) -> String {
    let host = server_host.trim();
    if host.contains("://")
        && let Ok(parsed) = url::Url::parse(host)
        && let Some(hostname) = parsed.host_str()
    {
        return hostname.to_owned();
    }
    let first = host.split('/').next().unwrap_or_default();
    if first.starts_with('[')
        && let Some(end) = first.find(']')
    {
        return first[..=end].to_ascii_lowercase();
    }
    first
        .split(':')
        .next()
        .unwrap_or_default()
        .to_ascii_lowercase()
}

fn read_json<T: serde::de::DeserializeOwned>(path: &Path) -> Result<Option<T>, OAuthError> {
    match fs::read(path) {
        Ok(bytes) => Ok(Some(serde_json::from_slice(&bytes)?)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

pub(super) fn atomic_json(path: &Path, value: &impl Serialize) -> Result<(), OAuthError> {
    let parent = path.parent().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "credential path has no parent",
        )
    })?;
    fs::create_dir_all(parent)?;
    let mut temporary = tempfile::Builder::new()
        .prefix("mcp-oauth-")
        .tempfile_in(parent)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        temporary
            .as_file()
            .set_permissions(fs::Permissions::from_mode(0o600))?;
    }
    serde_json::to_writer_pretty(&mut temporary, value)?;
    temporary.write_all(b"\n")?;
    // Persist the bytes before the rename: a crash must not leave an empty or truncated file,
    // which this store treats as corrupt credentials.
    temporary.as_file().sync_all()?;
    temporary.persist(path).map_err(|error| error.error)?;
    Ok(())
}

fn remove_file(path: &Path) -> Result<(), OAuthError> {
    match fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(error.into()),
    }
}
