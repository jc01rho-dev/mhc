use super::*;
use crate::auth::oauth::transport::HttpResponse;
use crate::utils::abort::AbortController;
use async_trait::async_trait;
use std::sync::Mutex;

#[derive(Default)]
struct RecordingTransport {
    requests: Mutex<Vec<HttpRequest>>,
    replies: Mutex<Vec<HttpResponse>>,
}

#[async_trait]
impl OAuthTransport for RecordingTransport {
    async fn execute(&self, request: HttpRequest, _: &AbortSignal) -> anyhow::Result<HttpResponse> {
        self.requests.lock().unwrap().push(request);
        Ok(self.replies.lock().unwrap().remove(0))
    }

    fn now_ms(&self) -> f64 {
        1_700_000_000_000.0
    }
}

fn client(transport: Arc<RecordingTransport>) -> TokenClient {
    TokenClient {
        client_id: "client".into(),
        client_secret: "secret".into(),
        token_url: "https://oauth.test/token".into(),
        transport,
    }
}

fn response(status: u16, body: &str, headers: Vec<(&str, &str)>) -> HttpResponse {
    HttpResponse {
        status,
        body: body.into(),
        headers: headers
            .into_iter()
            .map(|(a, b)| (a.into(), b.into()))
            .collect(),
    }
}

#[test]
fn generated_key_round_trips_without_debugging_secret_material() {
    let key = DpopKey::generate().unwrap();
    let serialized = serde_json::to_string(&key).unwrap();
    let restored: DpopKey = serde_json::from_str(&serialized).unwrap();
    assert_eq!(key.x, restored.x);
    assert_eq!(key.y, restored.y);
    assert!(!format!("{key:?}").contains(&key.pkcs8));
    assert_eq!(key.sign(b"deterministic input").unwrap().len(), 64);
}

#[test]
fn proof_signature_verifies_with_the_advertised_public_key() {
    let key = DpopKey::generate().unwrap();
    let proof = client(Arc::new(RecordingTransport::default()))
        .proof(&key, Some("code"), Some("nonce"), None)
        .unwrap();
    let (signed, signature) = proof.rsplit_once('.').unwrap();
    let header: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(signed.split('.').next().unwrap())
            .unwrap(),
    )
    .unwrap();
    let mut public_key = vec![4];
    public_key.extend(
        URL_SAFE_NO_PAD
            .decode(header["jwk"]["x"].as_str().unwrap())
            .unwrap(),
    );
    public_key.extend(
        URL_SAFE_NO_PAD
            .decode(header["jwk"]["y"].as_str().unwrap())
            .unwrap(),
    );
    let verifier = ring::signature::UnparsedPublicKey::new(
        &ring::signature::ECDSA_P256_SHA256_FIXED,
        public_key,
    );
    let signature = URL_SAFE_NO_PAD.decode(signature).unwrap();
    verifier.verify(signed.as_bytes(), &signature).unwrap();
    assert!(verifier.verify(b"tampered", &signature).is_err());
}

#[tokio::test]
async fn authorization_code_proof_uses_hashed_code_jti_and_form_encoded_request() {
    let transport = Arc::new(RecordingTransport::default());
    transport
        .replies
        .lock()
        .unwrap()
        .push(response(200, r#"{"access_token":"ok"}"#, vec![]));
    let key = DpopKey::generate().unwrap();
    let signal = AbortController::new().signal();
    let result = client(transport.clone())
        .request(
            &[("grant_type", "authorization_code"), ("code", "a b&c")],
            &key,
            Some("a b&c"),
            None,
            &signal,
        )
        .await
        .unwrap();
    assert_eq!(result.status, 200);
    let requests = transport.requests.lock().unwrap();
    assert!(
        requests[0]
            .body
            .as_deref()
            .unwrap()
            .contains("code=a+b%26c")
    );
    let proof = requests[0]
        .headers
        .iter()
        .find(|(name, _)| name == "DPoP")
        .unwrap()
        .1
        .as_str();
    let claims: Value = serde_json::from_slice(
        &URL_SAFE_NO_PAD
            .decode(proof.split('.').nth(1).unwrap())
            .unwrap(),
    )
    .unwrap();
    assert_eq!(
        claims["jti"],
        URL_SAFE_NO_PAD.encode(Sha256::digest(b"a b&c"))
    );
    assert_eq!(claims["htm"], "POST");
    assert_eq!(claims["htu"], "https://oauth.test/token");
}

#[tokio::test]
async fn nonce_then_clock_rejection_are_each_retried_once_and_final_nonce_is_retained() {
    let transport = Arc::new(RecordingTransport::default());
    transport.replies.lock().unwrap().extend([
        response(
            400,
            r#"{"error":"use_dpop_nonce"}"#,
            vec![("DPoP-Nonce", "n1")],
        ),
        response(
            400,
            r#"{"error":"invalid_dpop_proof"}"#,
            vec![("Date", "Tue, 14 Nov 2023 22:13:20 GMT")],
        ),
        response(200, r#"{"access_token":"ok"}"#, vec![("DPoP-Nonce", "n2")]),
    ]);
    let signal = AbortController::new().signal();
    let result = client(transport.clone())
        .request(
            &[("grant_type", "refresh_token")],
            &DpopKey::generate().unwrap(),
            None,
            None,
            &signal,
        )
        .await
        .unwrap();
    assert_eq!(result.nonce.as_deref(), Some("n2"));
    let requests = transport.requests.lock().unwrap();
    assert_eq!(requests.len(), 3);
    let decode = |index: usize| -> Value {
        let proof = requests[index]
            .headers
            .iter()
            .find(|(name, _)| name == "DPoP")
            .unwrap()
            .1
            .as_str();
        serde_json::from_slice(
            &URL_SAFE_NO_PAD
                .decode(proof.split('.').nth(1).unwrap())
                .unwrap(),
        )
        .unwrap()
    };
    assert!(decode(0).get("nonce").is_none());
    assert_eq!(decode(1)["nonce"], "n1");
    assert_eq!(decode(2)["nonce"], "n1");
    assert_eq!(decode(2)["iat"], 1_700_000_000);
    assert_ne!(decode(0)["jti"], decode(1)["jti"]);
}
