//! DPoP signing and token endpoint client for Google's per-user quota OAuth flow.
//!
//! The secret key is retained only as an encoded PKCS#8 document. Proof headers expose its public
//! P-256 coordinates; signatures use the fixed-width JOSE R||S representation required by ES256.

use crate::auth::oauth::transport::{HttpRequest, OAuthTransport};
use crate::utils::abort::AbortSignal;
use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use ring::rand::{SecureRandom, SystemRandom};
use ring::signature::{ECDSA_P256_SHA256_FIXED_SIGNING, EcdsaKeyPair, KeyPair};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use std::fmt;
use std::sync::Arc;

const TIMEOUT_MS: u64 = 30_000;
const ALGORITHM: &ring::signature::EcdsaSigningAlgorithm = &ECDSA_P256_SHA256_FIXED_SIGNING;

/// Serializable DPoP private key. Its encoded PKCS#8 bytes are secret; the custom Debug
/// implementation deliberately omits them.
#[derive(Clone, Serialize, Deserialize)]
pub(crate) struct DpopKey {
    pkcs8: String,
    x: String,
    y: String,
}

impl fmt::Debug for DpopKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DpopKey")
            .field("pkcs8", &"<redacted>")
            .finish()
    }
}

impl DpopKey {
    pub(crate) fn generate() -> anyhow::Result<Self> {
        let rng = SystemRandom::new();
        let encoded = EcdsaKeyPair::generate_pkcs8(ALGORITHM, &rng)
            .map_err(|_| anyhow::anyhow!("could not generate DPoP key"))?;
        let pair = EcdsaKeyPair::from_pkcs8(ALGORITHM, encoded.as_ref(), &rng)
            .map_err(|_| anyhow::anyhow!("could not load DPoP key"))?;
        let point = pair.public_key().as_ref();
        anyhow::ensure!(
            point.len() == 65 && point[0] == 4,
            "unexpected P-256 public key encoding"
        );
        Ok(Self {
            pkcs8: URL_SAFE_NO_PAD.encode(encoded.as_ref()),
            x: URL_SAFE_NO_PAD.encode(&point[1..33]),
            y: URL_SAFE_NO_PAD.encode(&point[33..65]),
        })
    }

    fn sign(&self, input: &[u8]) -> anyhow::Result<Vec<u8>> {
        let der = URL_SAFE_NO_PAD.decode(&self.pkcs8)?;
        let pair = EcdsaKeyPair::from_pkcs8(ALGORITHM, &der, &SystemRandom::new())
            .map_err(|_| anyhow::anyhow!("could not load DPoP key"))?;
        let signature = pair
            .sign(&SystemRandom::new(), input)
            .map_err(|_| anyhow::anyhow!("could not sign DPoP proof"))?;
        anyhow::ensure!(
            signature.as_ref().len() == 64,
            "unexpected ES256 signature length"
        );
        Ok(signature.as_ref().to_vec())
    }
}

pub(crate) struct TokenClient {
    pub client_id: String,
    pub client_secret: String,
    pub token_url: String,
    pub transport: Arc<dyn OAuthTransport>,
}

pub(crate) struct TokenResult {
    pub status: u16,
    pub body: Value,
    pub nonce: Option<String>,
}

impl TokenClient {
    pub(crate) async fn request(
        &self,
        params: &[(&str, &str)],
        key: &DpopKey,
        code: Option<&str>,
        initial_nonce: Option<&str>,
        signal: &AbortSignal,
    ) -> anyhow::Result<TokenResult> {
        let mut nonce = initial_nonce.map(str::to_owned);
        let mut iat = None;
        let mut nonce_retry = false;
        let mut clock_retry = false;
        // A request can be rejected once for each independent condition, in either order.
        for _ in 0..=2 {
            signal.throw_if_aborted().map_err(anyhow::Error::new)?;
            let proof = self.proof(key, code, nonce.as_deref(), iat)?;
            let body = {
                let mut form = url::form_urlencoded::Serializer::new(String::new());
                for (name, value) in params {
                    form.append_pair(name, value);
                }
                form.append_pair("client_id", &self.client_id);
                form.append_pair("client_secret", &self.client_secret);
                form.finish()
            };
            let response = tokio::select! {
                biased;
                () = signal.cancelled() => anyhow::bail!("Google token request cancelled"),
                result = self.transport.execute(HttpRequest {
                    method: "POST".into(),
                    url: self.token_url.clone(),
                    headers: vec![
                        ("Accept".into(), "application/json".into()),
                        ("Content-Type".into(), "application/x-www-form-urlencoded".into()),
                        ("DPoP".into(), proof),
                    ],
                    body: Some(body),
                    timeout_ms: Some(TIMEOUT_MS),
                }, signal) => result?,
            };
            let body = serde_json::from_str::<Value>(&response.body)
                .unwrap_or_else(|_| json!({"error": format!("HTTP {}", response.status)}));
            let response_nonce = response.header("dpop-nonce").map(str::to_owned);
            let error = body.get("error").and_then(Value::as_str);
            if error == Some("use_dpop_nonce") && !nonce_retry {
                if let Some(next) = response_nonce
                    .as_ref()
                    .filter(|n| Some(n.as_str()) != nonce.as_deref())
                {
                    nonce = Some(next.clone());
                    nonce_retry = true;
                    continue;
                }
            }
            if error == Some("invalid_dpop_proof") && !clock_retry {
                if let Some(date) = response
                    .header("date")
                    .and_then(|s| chrono::DateTime::parse_from_rfc2822(s).ok())
                {
                    iat = Some(date.timestamp().try_into()?);
                    clock_retry = true;
                    continue;
                }
            }
            return Ok(TokenResult {
                status: response.status,
                body,
                nonce: response_nonce.or(nonce),
            });
        }
        unreachable!("bounded DPoP retries always return a token response")
    }

    fn proof(
        &self,
        key: &DpopKey,
        code: Option<&str>,
        nonce: Option<&str>,
        iat: Option<u64>,
    ) -> anyhow::Result<String> {
        let rng = SystemRandom::new();
        let jti = if let Some(code) = code {
            URL_SAFE_NO_PAD.encode(Sha256::digest(code.as_bytes()))
        } else {
            let mut random = [0u8; 24];
            rng.fill(&mut random)
                .map_err(|_| anyhow::anyhow!("could not generate DPoP proof identifier"))?;
            URL_SAFE_NO_PAD.encode(random)
        };
        let header = json!({"typ":"dpop+jwt", "alg":"ES256", "jwk":{"kty":"EC", "crv":"P-256", "x":key.x, "y":key.y}});
        let mut payload = json!({"jti":jti,"htm":"POST","htu":self.token_url,"iat":iat.unwrap_or_else(|| (self.transport.now_ms() / 1000.0) as u64)});
        if let Some(nonce) = nonce {
            payload["nonce"] = Value::String(nonce.to_owned());
        }
        let head = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&header)?);
        let body = URL_SAFE_NO_PAD.encode(serde_json::to_vec(&payload)?);
        let signing_input = format!("{head}.{body}");
        let signature = key.sign(signing_input.as_bytes())?;
        Ok(format!(
            "{signing_input}.{}",
            URL_SAFE_NO_PAD.encode(signature)
        ))
    }
}

#[cfg(test)]
#[path = "google_per_user_quota_token_tests.rs"]
mod tests;
