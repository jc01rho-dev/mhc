//! Port of senpi `core/secret-fill/resolvers.ts` + `core/secret-fill/scrub.ts` (senpi#7945).
//!
//! Fill by secret reference: an extension registers one resolver per reference prefix; a browser library
//! in the eval kernel asks the session to resolve a reference for the origin the browser reports, and the
//! value goes to that library only, never to the model. A resolved value joins the session scrub before it
//! is returned, so no later output of the session can carry it.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};

use crate::ExtensionFuture;
use crate::types::{ExtensionFailure, JsonValue};

/// What a scrubbed secret reads as in every output of the session.
pub const FILLED_SECRET_MASK: &str = "[secret]";
/// A shorter value would blank unrelated text; the browser library masks its own reads of the filled field.
const FILLED_SECRET_MIN_LENGTH: usize = 4;

/// How long a resolver may take before the fill is answered `unavailable`.
pub const SECRET_RESOLVE_TIMEOUT_MS: u64 = 10_000;

/// senpi `SECRET_RESOLVER_CODES`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretResolverCode {
    NotFound,
    OriginMismatch,
    UnverifiedSender,
    NotAllowed,
    Unavailable,
}

impl SecretResolverCode {
    pub const ALL: [Self; 5] = [
        Self::NotFound,
        Self::OriginMismatch,
        Self::UnverifiedSender,
        Self::NotAllowed,
        Self::Unavailable,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotFound => "not_found",
            Self::OriginMismatch => "origin_mismatch",
            Self::UnverifiedSender => "unverified_sender",
            Self::NotAllowed => "not_allowed",
            Self::Unavailable => "unavailable",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        Self::ALL.into_iter().find(|code| code.as_str() == value)
    }
}

/// senpi `SecretResolutionCode`: a resolver code plus the caller-side `no_resolver`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum SecretResolutionCode {
    Resolver(SecretResolverCode),
    NoResolver,
}

impl SecretResolutionCode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Resolver(code) => code.as_str(),
            Self::NoResolver => "no_resolver",
        }
    }
}

/// What a resolver answers: the value, or a refusal code.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretResolverAnswer {
    Value(String),
    Refused(SecretResolverCode),
}

/// What `ctx.resolveSecretForFill` answers: the value, or any refusal code.
///
/// Serializes to senpi's wire shape (secret-fill/resolvers.ts `SecretFillResolution`): `{ok: true, value}` or
/// `{ok: false, code}`. The tag is the boolean the browser library tests, so it cannot be derived from the
/// variant name.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum SecretFillResolution {
    Value(String),
    Refused(SecretResolutionCode),
}

impl serde::Serialize for SecretFillResolution {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeStruct;
        let mut state = serializer.serialize_struct("SecretFillResolution", 2)?;
        match self {
            Self::Value(value) => {
                state.serialize_field("ok", &true)?;
                state.serialize_field("value", value)?;
            }
            Self::Refused(code) => {
                state.serialize_field("ok", &false)?;
                // `SecretResolutionCode::Resolver` nests, but upstream's code is one flat string.
                state.serialize_field("code", code.as_str())?;
            }
        }
        state.end()
    }
}

impl<'de> serde::Deserialize<'de> for SecretFillResolution {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        use serde::de::Error as _;
        #[derive(serde::Deserialize)]
        struct Wire {
            ok: bool,
            #[serde(default)]
            value: Option<String>,
            #[serde(default)]
            code: Option<String>,
        }
        let wire = Wire::deserialize(deserializer)?;
        if wire.ok {
            return wire
                .value
                .map(Self::Value)
                .ok_or_else(|| D::Error::custom("a resolved fill carries a value"));
        }
        let code = wire
            .code
            .ok_or_else(|| D::Error::custom("a refused fill carries a code"))?;
        let code = match SecretResolverCode::parse(&code) {
            Some(resolver) => SecretResolutionCode::Resolver(resolver),
            None if code == SecretResolutionCode::NoResolver.as_str() => {
                SecretResolutionCode::NoResolver
            }
            None => {
                return Err(D::Error::custom(format!(
                    "unknown fill refusal code {code}"
                )));
            }
        };
        Ok(Self::Refused(code))
    }
}

impl SecretFillResolution {
    pub fn is_ok(&self) -> bool {
        matches!(self, Self::Value(_))
    }

    pub fn code(&self) -> Option<SecretResolutionCode> {
        match self {
            Self::Value(_) => None,
            Self::Refused(code) => Some(*code),
        }
    }
}

/// senpi `SecretFillRequest`: the reference and the origin the browser reports for the field.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretFillRequest {
    pub reference: String,
    pub origin: String,
}

/// The signal a fill carries. The resolver chain builds it with `AbortController` and races it against the
/// deadline, so it is `maho_ai`'s cancellable signal; `maho_ext_api::AbortSignal` is the separate watch-based
/// tool-call signal, and the two are not interchangeable. This one alias is the single conversion point: every
/// `resolve_secret_for_fill` signature and call site names it instead of repeating the path.
pub type SecretFillSignal = maho_ai::utils::abort::AbortSignal;

/// senpi `SecretResolverRequest`: the resolver's own view, with the signal it must honour.
#[derive(Clone, Debug)]
pub struct SecretResolverRequest {
    pub reference: String,
    pub origin: String,
    pub signal: SecretFillSignal,
}

/// senpi `SecretResolverRegistration`: one provider per reference prefix (`typevault://mail-otp/`).
#[derive(Clone)]
pub struct SecretResolverRegistration {
    /// A scheme prefix such as `typevault://mail-otp/`; it ends in `/`. The longest matching prefix wins.
    pub prefix: String,
    /// Answers the value or a refusal code. Its own error never surfaces, since it may quote the value.
    pub resolve: Arc<
        dyn Fn(SecretResolverRequest) -> ExtensionFuture<'static, SecretResolverAnswer>
            + Send
            + Sync,
    >,
    /// The extension that registered it, named by a conflict error.
    pub extension_path: String,
}

/// senpi `SecretResolverConflictError`: a prefix is registered by one extension only.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SecretResolverConflict {
    pub prefix: String,
    pub owner: String,
    pub extension_path: String,
}

impl SecretResolverConflict {
    pub fn message(&self) -> String {
        format!(
            "Secret resolver prefix \"{}\" from \"{}\" is already registered by \"{}\".",
            self.prefix, self.extension_path, self.owner
        )
    }

    pub fn to_failure(&self) -> ExtensionFailure {
        ExtensionFailure::new(self.message())
    }
}

/// Whether `origin` is a serialized URL origin: `scheme://host[:port]`, never `null`, with no path,
/// query, fragment, credentials, uppercase host, or scheme default port.
fn is_serialized_origin(origin: &str) -> bool {
    let Some((scheme, rest)) = origin.split_once("://") else {
        return false;
    };
    if scheme.is_empty()
        || !scheme.starts_with(|c: char| c.is_ascii_lowercase())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
    {
        return false;
    }
    if rest.is_empty() || rest.contains(['/', '?', '#', '@', '\\', ' ', '\t', '\n', '\r']) {
        return false;
    }
    let (host, port) = if let Some(after_open) = rest.strip_prefix('[') {
        let Some((ipv6, tail)) = after_open.split_once(']') else {
            return false;
        };
        if ipv6.chars().any(|c| c.is_ascii_uppercase())
            || ipv6.parse::<std::net::Ipv6Addr>().is_err()
        {
            return false;
        }
        let port = if tail.is_empty() {
            None
        } else if let Some(port) = tail.strip_prefix(':') {
            Some(port)
        } else {
            return false;
        };
        (None, port)
    } else {
        let (host, port) = match rest.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (rest, None),
        };
        (Some(host), port)
    };
    if let Some(host) = host
        && !host.split('.').all(|label| {
            !label.is_empty()
                && !label.starts_with('-')
                && !label.ends_with('-')
                && label
                    .chars()
                    .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
        })
    {
        return false;
    }
    if let Some(port) = port {
        if port.is_empty()
            || (port.len() > 1 && port.starts_with('0'))
            || !port.bytes().all(|byte| byte.is_ascii_digit())
            || port.parse::<u16>().is_err()
        {
            return false;
        }
        let default_port = match scheme {
            "http" | "ws" => "80",
            "https" | "wss" => "443",
            "ftp" => "21",
            _ => "",
        };
        if port == default_port && !default_port.is_empty() {
            return false;
        }
    }
    true
}

#[derive(Clone)]
struct RegisteredResolver {
    registration: SecretResolverRegistration,
}

/// senpi `SecretResolvers`: the session's prefix table.
#[derive(Clone)]
pub struct SecretResolvers {
    inner: Arc<Mutex<BTreeMap<String, RegisteredResolver>>>,
    timeout_ms: u64,
}

impl Default for SecretResolvers {
    fn default() -> Self {
        Self::new()
    }
}

impl SecretResolvers {
    pub fn new() -> Self {
        Self::with_timeout(SECRET_RESOLVE_TIMEOUT_MS)
    }

    pub fn with_timeout(timeout_ms: u64) -> Self {
        Self {
            inner: Arc::default(),
            timeout_ms,
        }
    }

    fn check_registrable(
        registered: &BTreeMap<String, RegisteredResolver>,
        registration: &SecretResolverRegistration,
    ) -> Result<(), ExtensionFailure> {
        validate_secret_prefix(&registration.prefix)?;
        if let Some(existing) = registered.get(&registration.prefix) {
            return Err(SecretResolverConflict {
                prefix: registration.prefix.clone(),
                owner: existing.registration.extension_path.clone(),
                extension_path: registration.extension_path.clone(),
            }
            .to_failure());
        }
        Ok(())
    }

    /// Registers one prefix atomically under a single lock. Refuses a malformed prefix or one already owned.
    pub fn register(
        &self,
        registration: SecretResolverRegistration,
    ) -> Result<(), ExtensionFailure> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::check_registrable(&inner, &registration)?;
        inner.insert(
            registration.prefix.clone(),
            RegisteredResolver { registration },
        );
        Ok(())
    }

    /// Validates and inserts a batch atomically under a single lock: any malformed prefix, existing owner,
    /// or intra-batch duplicate refuses the whole batch without mutating the table.
    pub fn register_batch(
        &self,
        registrations: Vec<SecretResolverRegistration>,
    ) -> Result<(), ExtensionFailure> {
        let mut inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        {
            let mut staged: BTreeMap<&str, &str> = BTreeMap::new();
            for registration in &registrations {
                Self::check_registrable(&inner, registration)?;
                if let Some(owner) = staged.insert(
                    registration.prefix.as_str(),
                    registration.extension_path.as_str(),
                ) {
                    return Err(SecretResolverConflict {
                        prefix: registration.prefix.clone(),
                        owner: owner.to_owned(),
                        extension_path: registration.extension_path.clone(),
                    }
                    .to_failure());
                }
            }
        }
        for registration in registrations {
            inner.insert(
                registration.prefix.clone(),
                RegisteredResolver { registration },
            );
        }
        Ok(())
    }

    /// Throws what [`Self::register`] would throw, without registering: a loading extension stages the
    /// registration, so an extension that fails to load leaves no resolver behind.
    pub fn assert_registrable(
        &self,
        registration: &SecretResolverRegistration,
    ) -> Result<(), ExtensionFailure> {
        let inner = self
            .inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        Self::check_registrable(&inner, registration)
    }

    pub fn is_empty(&self) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .is_empty()
    }

    pub fn len(&self) -> usize {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .len()
    }

    /// The prefix that answers `reference`: the longest match, and never the bare prefix itself.
    pub fn matching_prefix(&self, reference: &str) -> Option<String> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .keys()
            .filter(|prefix| {
                reference.starts_with(prefix.as_str()) && reference.len() > prefix.len()
            })
            .max_by_key(|prefix| prefix.len())
            .cloned()
    }

    fn resolver_for(&self, reference: &str) -> Option<SecretResolverRegistration> {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .iter()
            .filter(|(prefix, _)| {
                reference.starts_with(prefix.as_str()) && reference.len() > prefix.len()
            })
            .max_by_key(|(prefix, _)| prefix.len())
            .map(|(_, registered)| registered.registration.clone())
    }

    /// Whether a prefix is currently registered, so a caller can see what a reload retired.
    pub fn owns_prefix(&self, prefix: &str) -> bool {
        self.inner
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .contains_key(prefix)
    }

    /// Answers a code for every failure; a resolver's own error never surfaces, since it may quote the
    /// value. A value is added to `scrub` (the session's) before it is returned; without a session scrub
    /// nothing is resolved.
    pub async fn resolve(
        &self,
        request: &SecretFillRequest,
        scrub: Option<&FilledSecretScrub>,
        signal: Option<SecretFillSignal>,
    ) -> SecretFillResolution {
        let Some(resolver) = self.resolver_for(&request.reference) else {
            return SecretFillResolution::Refused(SecretResolutionCode::NoResolver);
        };
        if !is_serialized_origin(&request.origin) {
            return SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::NotAllowed,
            ));
        }
        let Some(scrub) = scrub.cloned() else {
            return SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable,
            ));
        };
        // Fail closed before invoking the resolver if the caller already aborted.
        if signal.as_ref().is_some_and(SecretFillSignal::aborted) {
            return SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable,
            ));
        }
        // The resolver sees a signal that aborts on the deadline or on the caller's abort, so it can stop
        // work it no longer needs to finish; either way the fill is answered `unavailable`.
        let controller = maho_ai::utils::abort::AbortController::new();
        let _caller_abort_guard = signal.as_ref().map(|caller| {
            let resolver_controller = controller.clone();
            let id = caller.add_abort_listener(move |_| resolver_controller.abort(None));
            AbortListenerGuard { signal: caller, id }
        });
        if signal.as_ref().is_some_and(SecretFillSignal::aborted) {
            return SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable,
            ));
        }
        let deadline = std::time::Duration::from_millis(self.timeout_ms);
        let answer = (resolver.resolve)(SecretResolverRequest {
            reference: request.reference.clone(),
            origin: request.origin.clone(),
            signal: controller.signal(),
        });
        let answer = await_answer(answer, signal.as_ref(), deadline).await;
        controller.abort(None);
        if signal.as_ref().is_some_and(SecretFillSignal::aborted) {
            return SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable,
            ));
        }
        match answer {
            Some(Ok(SecretResolverAnswer::Value(value))) if !value.is_empty() => {
                scrub.add(&value);
                SecretFillResolution::Value(value)
            }
            Some(Ok(SecretResolverAnswer::Refused(code))) => {
                SecretFillResolution::Refused(SecretResolutionCode::Resolver(code))
            }
            // A throwing resolver, an empty value or an answer that took longer than the deadline.
            Some(Ok(SecretResolverAnswer::Value(_))) | Some(Err(_)) | None => {
                SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                    SecretResolverCode::Unavailable,
                ))
            }
        }
    }
}

struct AbortListenerGuard<'a> {
    signal: &'a SecretFillSignal,
    id: maho_ai::utils::abort::ListenerId,
}

impl Drop for AbortListenerGuard<'_> {
    fn drop(&mut self) {
        self.signal.remove_abort_listener(self.id);
    }
}

/// The resolver's answer, or `None` when the deadline or the caller's abort ended the wait first.
async fn await_answer(
    answer: ExtensionFuture<'static, SecretResolverAnswer>,
    signal: Option<&SecretFillSignal>,
    deadline: std::time::Duration,
) -> Option<Result<SecretResolverAnswer, ExtensionFailure>> {
    if signal.is_some_and(SecretFillSignal::aborted) {
        return None;
    }
    let bounded = async {
        match signal {
            Some(signal) => maho_ai::utils::abort::race_with_abort_signal(answer, signal)
                .await
                .ok()
                .filter(|_| !signal.aborted()),
            None => Some(answer.await),
        }
    };
    tokio::time::timeout(deadline, bounded)
        .await
        .unwrap_or(None)
}

/// `^[a-z][a-z0-9+.-]*:\/\/(?:[^\s]*\/)?$`: a lowercase scheme, `://`, then nothing or a path ending in `/`.
pub fn validate_secret_prefix(prefix: &str) -> Result<(), ExtensionFailure> {
    let refusal = || {
        ExtensionFailure::new(
            "Secret resolver prefix must be a lowercase \"<scheme>://\" optionally followed by a path ending in \"/\".",
        )
    };
    let Some((scheme, rest)) = prefix.split_once("://") else {
        return Err(refusal());
    };
    if scheme.is_empty()
        || !scheme.starts_with(|c: char| c.is_ascii_lowercase())
        || !scheme
            .chars()
            .all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || matches!(c, '+' | '-' | '.'))
    {
        return Err(refusal());
    }
    if rest.is_empty() {
        return Ok(());
    }
    if !rest.ends_with('/') || rest.chars().any(char::is_whitespace) {
        return Err(refusal());
    }
    Ok(())
}

#[derive(Debug, Default)]
struct ScrubPattern {
    values: Vec<String>,
    /// Every encoded form plus `FILLED_SECRET_MASK` once active, sorted longest byte length first.
    forms: Vec<String>,
    /// Indices into `forms` bucketed by first UTF-8 byte, preserving longest-first order within each bucket.
    by_first_byte: Vec<Vec<usize>>,
}

/// The session's resolved secrets. Append-only for the session's lifetime: a value once handed to a
/// browser field stays masked in every later output, raw or in a common encoding (JSON, URL, base64, hex).
#[derive(Clone, Debug, Default)]
pub struct FilledSecretScrub {
    pattern: Arc<Mutex<ScrubPattern>>,
}

impl FilledSecretScrub {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn is_active(&self) -> bool {
        !self
            .pattern
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .forms
            .is_empty()
    }

    /// Records a value and every common encoding of it incrementally. Values shorter than four characters are ignored.
    pub fn add(&self, value: &str) {
        if value.chars().count() < FILLED_SECRET_MIN_LENGTH {
            return;
        }
        let mut pattern = self
            .pattern
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pattern.values.iter().any(|existing| existing == value) {
            return;
        }
        pattern.values.push(value.to_owned());
        if pattern.forms.is_empty() {
            // Including the mask in the same longest-match table preserves existing masks whole while
            // letting longer secrets that contain `[secret]` still match and be masked in full.
            pattern.forms.push(FILLED_SECRET_MASK.to_owned());
        }
        for form in encodings(value) {
            if form.chars().count() >= FILLED_SECRET_MIN_LENGTH && !pattern.forms.contains(&form) {
                pattern.forms.push(form);
            }
        }
        pattern.forms.sort_by(|left, right| {
            right
                .len()
                .cmp(&left.len())
                .then_with(|| (right == FILLED_SECRET_MASK).cmp(&(left == FILLED_SECRET_MASK)))
                .then_with(|| left.cmp(right))
        });
        let mut by_first_byte = vec![Vec::new(); 256];
        for (index, form) in pattern.forms.iter().enumerate() {
            if let Some(&first) = form.as_bytes().first() {
                by_first_byte[usize::from(first)].push(index);
            }
        }
        pattern.by_first_byte = by_first_byte;
    }

    /// Single-pass longest-match scan indexed by leading byte; idempotent, never nests `[secret]`,
    /// and masks secrets that themselves contain `[secret]` in full.
    pub fn text(&self, text: &str) -> String {
        let pattern = self
            .pattern
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if pattern.forms.is_empty() || text.len() < FILLED_SECRET_MIN_LENGTH {
            return text.to_owned();
        }
        let bytes = text.as_bytes();
        let mut out: Option<String> = None;
        let mut copied = 0usize;
        let mut pos = 0usize;
        while pos < bytes.len() {
            let bucket = &pattern.by_first_byte[usize::from(bytes[pos])];
            let matched = if bucket.is_empty() {
                None
            } else {
                bucket
                    .iter()
                    .map(|&index| pattern.forms[index].as_str())
                    .find(|form| bytes[pos..].starts_with(form.as_bytes()))
            };
            if let Some(form) = matched {
                if form != FILLED_SECRET_MASK {
                    let buf = out.get_or_insert_with(|| String::with_capacity(text.len()));
                    buf.push_str(&text[copied..pos]);
                    buf.push_str(FILLED_SECRET_MASK);
                    copied = pos + form.len();
                }
                pos += form.len();
            } else {
                let step = if bytes[pos] < 0x80 {
                    1
                } else {
                    text[pos..].chars().next().map_or(1, char::len_utf8)
                };
                pos += step;
            }
        }
        match out {
            Some(mut buf) => {
                buf.push_str(&text[copied..]);
                buf
            }
            None => text.to_owned(),
        }
    }

    /// A scrubbed copy, for values the session records but does not own (a tool call's arguments): the
    /// original is untouched.
    pub fn masked(&self, value: &JsonValue) -> JsonValue {
        if !self.is_active() {
            return value.clone();
        }
        let mut copy = value.clone();
        self.in_place(&mut copy);
        copy
    }

    /// Rewrites every string key and string value in a graph in place, so the object agent state keeps, the
    /// transcript persists and every listener reads is the scrubbed one. An image block's `data` bytes are
    /// left as they are: they are pixels, not text, and masking them would corrupt the image.
    pub fn in_place(&self, root: &mut JsonValue) {
        if !self.is_active() {
            return;
        }
        self.in_place_node(root);
    }

    fn in_place_node(&self, node: &mut JsonValue) {
        match node {
            JsonValue::String(text) => {
                let scrubbed = self.text(text);
                if scrubbed != *text {
                    *text = scrubbed;
                }
            }
            JsonValue::Array(items) => {
                for item in items {
                    self.in_place_node(item);
                }
            }
            JsonValue::Object(map) => {
                // Only this block's `data` bytes are pixels: its other fields are still text and are masked
                // (upstream `isImageBytes(node, key)` is a per-key test, not a per-node skip).
                let keeps_data_bytes = is_image_bytes(map);
                let mut rewritten = serde_json::Map::with_capacity(map.len());
                for (key, mut value) in std::mem::take(map) {
                    let keep_bytes = keeps_data_bytes && key == "data";
                    if !keep_bytes {
                        self.in_place_node(&mut value);
                    }
                    let key = if keep_bytes {
                        key
                    } else {
                        // Two keys that mask to the same text must not collapse into one: keep both values.
                        unique_key(&self.text(&key), |candidate| {
                            rewritten.contains_key(candidate)
                        })
                    };
                    rewritten.insert(key, value);
                }
                *map = rewritten;
            }
            JsonValue::Null | JsonValue::Bool(_) | JsonValue::Number(_) => {}
        }
    }

    /// senpi `_handleAgentEvent`: scrub the message an agent event carries, in place, before any listener reads
    /// it (senpi#7945). Tool execution arguments and results are scrubbed in place too: the event holds the
    /// copy the transcript sees.
    ///
    /// The agent keeps its own copy of these messages, so this reaches listeners, the transcript and the TUI,
    /// not the model context; that is masked at the request gate. Fields are rewritten one by one rather than
    /// through a serialized round trip, so a structural tag is never rewritten and a field cannot silently
    /// escape: every variant is matched exhaustively.
    pub fn scrub_agent_event(&self, event: &mut maho_agent::types::AgentEvent) {
        use maho_agent::types::AgentEvent;
        if !self.is_active() {
            return;
        }
        match event {
            AgentEvent::MessageStart { message, .. } | AgentEvent::MessageEnd { message } => {
                self.scrub_message(message)
            }
            AgentEvent::MessageUpdate {
                message,
                assistant_message_event,
                ..
            } => {
                self.scrub_message(message);
                self.scrub_assistant_message_event(assistant_message_event);
            }
            AgentEvent::TurnEnd {
                message,
                tool_results,
            } => {
                self.scrub_message(message);
                for result in tool_results.iter_mut() {
                    self.scrub_tool_result_message(result);
                }
            }
            AgentEvent::AgentEnd { messages } => {
                for message in messages.iter_mut() {
                    self.scrub_message(message);
                }
            }
            AgentEvent::ToolExecutionStart { args, .. } => self.in_place(args),
            AgentEvent::ToolExecutionUpdate {
                args,
                partial_result,
                ..
            } => {
                self.in_place(args);
                self.in_place(partial_result);
            }
            AgentEvent::ToolExecutionEnd { result, .. } => self.in_place(result),
            AgentEvent::AgentStart | AgentEvent::TurnStart => {}
        }
    }

    /// Scrubs one agent message, in place.
    pub fn scrub_message(&self, message: &mut maho_agent::types::AgentMessage) {
        use maho_agent::types::{AgentMessage, CustomAgentMessage};
        if !self.is_active() {
            return;
        }
        match message {
            AgentMessage::Llm(message) => self.scrub_llm_message(message),
            AgentMessage::Custom(custom) => match custom {
                CustomAgentMessage::BashExecution(bash) => {
                    bash.command = self.text(&bash.command);
                    bash.output = self.text(&bash.output);
                    if let Some(path) = bash.full_output_path.as_mut() {
                        *path = self.text(path);
                    }
                }
                CustomAgentMessage::Custom(custom) => {
                    match &mut custom.content {
                        maho_agent::harness::messages::CustomMessageContent::Text(text) => {
                            *text = self.text(text);
                        }
                        maho_agent::harness::messages::CustomMessageContent::Blocks(blocks) => {
                            self.scrub_content_blocks(blocks);
                        }
                    }
                    if let Some(details) = custom.details.as_mut() {
                        self.in_place(details);
                    }
                }
                CustomAgentMessage::BranchSummary(summary) => {
                    summary.summary = self.text(&summary.summary);
                }
                CustomAgentMessage::CompactionSummary(summary) => {
                    summary.summary = self.text(&summary.summary);
                    if let Some(details) = summary.details.as_mut() {
                        self.in_place(details);
                    }
                }
            },
        }
    }

    /// Scrubs one LLM message, in place.
    pub fn scrub_llm_message(&self, message: &mut maho_ai::types::Message) {
        use maho_ai::types::Message;
        if !self.is_active() {
            return;
        }
        match message {
            Message::System(system) => {
                self.scrub_user_content(&mut system.content);
                if let Some(prefix) = &mut system.stable_prefix {
                    *prefix = self.text(prefix);
                }
                for (key, section) in std::mem::take(&mut system.sections) {
                    let masked_key = self.text(&key);
                    let key = unique_key(&masked_key, |candidate| {
                        system.sections.contains_key(candidate)
                    });
                    let section = section.as_deref().map(|section| self.text(section));
                    system.sections.insert(key, section);
                }
            }
            Message::User(user) => self.scrub_user_content(&mut user.content),
            Message::Assistant(assistant) => {
                self.scrub_assistant(std::sync::Arc::make_mut(assistant));
            }
            Message::ToolResult(result) => self.scrub_tool_result_message(result),
            Message::ConfigurationUpdate(update) => {
                self.scrub_content_blocks(&mut update.content);
                update.effort = self.text(&update.effort);
            }
        }
    }

    /// Scrubs a user or system message's content.
    pub fn scrub_user_content(&self, content: &mut maho_ai::types::UserContent) {
        match content {
            maho_ai::types::UserContent::Text(text) => *text = self.text(text),
            maho_ai::types::UserContent::Blocks(blocks) => self.scrub_content_blocks(blocks),
        }
    }

    /// Scrubs every text field of every content block, in place. A block's variant tag is structural and is
    /// never rewritten; an image's bytes are pixels and are kept.
    pub fn scrub_content_blocks(&self, blocks: &mut [maho_ai::types::ContentBlock]) {
        use maho_ai::types::ContentBlock;
        if !self.is_active() {
            return;
        }
        for block in blocks {
            match block {
                ContentBlock::Text(text) => {
                    text.text = self.text(&text.text);
                    text.text_signature = text
                        .text_signature
                        .as_deref()
                        .map(|signature| self.text(signature));
                }
                ContentBlock::Thinking(thinking) => {
                    thinking.thinking = self.text(&thinking.thinking);
                    thinking.thinking_signature = thinking
                        .thinking_signature
                        .as_deref()
                        .map(|signature| self.text(signature));
                }
                ContentBlock::Image(_) | ContentBlock::Audio(_) | ContentBlock::Video(_) => {}
                ContentBlock::ToolCall(call) => {
                    call.id = self.text(&call.id);
                    call.name = self.text(&call.name);
                    let arguments = std::mem::take(&mut call.arguments);
                    call.arguments = self.masked_object(arguments);
                    call.error_message = call
                        .error_message
                        .as_deref()
                        .map(|message| self.text(message));
                    call.thought_signature = call
                        .thought_signature
                        .as_deref()
                        .map(|signature| self.text(signature));
                    call.namespace = call
                        .namespace
                        .as_deref()
                        .map(|namespace| self.text(namespace));
                }
                ContentBlock::ProviderNative(native) => {
                    native.subtype = self.text(&native.subtype);
                    self.in_place(&mut native.raw);
                }
            }
        }
    }

    /// Scrubs an assistant message in place.
    pub fn scrub_assistant(&self, assistant: &mut maho_ai::types::AssistantMessage) {
        if !self.is_active() {
            return;
        }
        self.scrub_content_blocks(&mut assistant.content);
        if let Some(error) = assistant.error_message.as_mut() {
            *error = self.text(error);
        }
    }

    /// Scrubs an assistant message event's own text: the streaming deltas, the partial message and the final one.
    pub fn scrub_assistant_message_event(&self, event: &mut maho_ai::types::AssistantMessageEvent) {
        use maho_ai::types::AssistantMessageEvent as Event;
        if !self.is_active() {
            return;
        }
        match event {
            Event::Start { partial }
            | Event::TextStart { partial, .. }
            | Event::ThinkingStart { partial, .. }
            | Event::ToolcallStart { partial, .. } => self.scrub_assistant(partial),
            Event::TextDelta { delta, partial, .. }
            | Event::ThinkingDelta { delta, partial, .. }
            | Event::ToolcallDelta { delta, partial, .. } => {
                *delta = self.text(delta);
                self.scrub_assistant(partial);
            }
            Event::TextEnd {
                content, partial, ..
            }
            | Event::ThinkingEnd {
                content, partial, ..
            } => {
                *content = self.text(content);
                self.scrub_assistant(partial);
            }
            Event::ToolcallEnd {
                tool_call, partial, ..
            } => {
                let mut block = maho_ai::types::ContentBlock::ToolCall(tool_call.clone());
                self.scrub_content_blocks(std::slice::from_mut(&mut block));
                if let maho_ai::types::ContentBlock::ToolCall(scrubbed) = block {
                    *tool_call = scrubbed;
                }
                self.scrub_assistant(partial);
            }
            Event::Done { message, .. } => self.scrub_assistant(message),
            Event::Error { error, .. } => self.scrub_assistant(error),
        }
    }

    /// Scrubs one tool result's content, details and structured content, in place: a `tool_result` handler and
    /// the transcript read this copy (senpi#7945).
    pub fn scrub_tool_result(&self, result: &mut maho_agent::types::AgentToolResult) {
        if !self.is_active() {
            return;
        }
        self.scrub_content_blocks(&mut result.content);
        self.in_place(&mut result.details);
        if let Some(structured) = result.structured_content.as_mut() {
            self.in_place(structured);
        }
    }

    /// Scrubs a whole tool result, every text-bearing field of it.
    pub fn scrub_whole_tool_result(&self, result: &mut maho_agent::types::AgentToolResult) {
        if !self.is_active() {
            return;
        }
        self.scrub_tool_result(result);
        if let Some(names) = result.added_tool_names.as_mut() {
            for name in names {
                *name = self.text(name);
            }
        }
        if let Some(nested) = result.nested_calls.as_mut() {
            self.scrub_nested_calls(nested);
        }
    }

    /// Scrubs one tool-result message, in place: its content blocks, its details, its structured details and
    /// the names it added.
    pub fn scrub_tool_result_message(&self, result: &mut maho_ai::types::ToolResultMessage) {
        if !self.is_active() {
            return;
        }
        result.tool_call_id = self.text(&result.tool_call_id);
        result.tool_name = self.text(&result.tool_name);
        self.scrub_content_blocks(&mut result.content);
        if let Some(details) = result.details.as_mut() {
            self.in_place(details);
        }
        if let Some(names) = result.added_tool_names.as_mut() {
            for name in names {
                *name = self.text(name);
            }
        }
        if let Some(nested) = result.nested_calls.as_mut() {
            self.scrub_nested_calls(nested);
        }
    }

    fn scrub_nested_calls(&self, nested: &mut maho_ai::types::NestedToolCalls) {
        for call in nested.calls.iter_mut() {
            call.id = self.text(&call.id);
            call.name = self.text(&call.name);
            if let Some(arguments) = call.arguments.take() {
                call.arguments = Some(self.masked_object(arguments));
            }
            call.error = call.error.as_deref().map(|error| self.text(error));
        }
    }

    /// Masks a string-keyed object, keeping every key distinct: two keys that mask to the same text would
    /// otherwise collapse and one of their values would be lost.
    pub fn masked_object(
        &self,
        map: serde_json::Map<String, JsonValue>,
    ) -> serde_json::Map<String, JsonValue> {
        let mut masked = serde_json::Map::with_capacity(map.len());
        for (key, mut value) in map {
            self.in_place_node(&mut value);
            let key = unique_key(&self.text(&key), |candidate| masked.contains_key(candidate));
            masked.insert(key, value);
        }
        masked
    }
}

/// An image block's bytes are pixels, not text: masking them would corrupt the image without hiding anything.
fn is_image_bytes(map: &serde_json::Map<String, JsonValue>) -> bool {
    map.get("type").and_then(JsonValue::as_str) == Some("image")
        && map.get("mimeType").and_then(JsonValue::as_str).is_some()
        && map.contains_key("data")
}

/// Keeps two keys that mask to the same text from collapsing into one and dropping a value.
fn unique_key(wanted: &str, is_taken: impl Fn(&str) -> bool) -> String {
    if !is_taken(wanted) {
        return wanted.to_string();
    }
    for suffix in 2.. {
        let candidate = format!("{wanted}#{suffix}");
        if !is_taken(&candidate) {
            return candidate;
        }
    }
    unreachable!("an unbounded suffix search always finds a free key")
}

fn uri_component(value: &str) -> String {
    let mut encoded = String::new();
    for byte in value.bytes() {
        let unreserved = byte.is_ascii_alphanumeric()
            || matches!(
                byte,
                b'-' | b'_' | b'.' | b'!' | b'~' | b'*' | b'\'' | b'(' | b')'
            );
        if unreserved {
            encoded.push(byte as char);
        } else {
            encoded.push_str(&format!("%{byte:02X}"));
        }
    }
    encoded
}

fn form_component(value: &str) -> String {
    uri_component(value).replace("%20", "+")
}

const BASE64_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
const BASE64URL_ALPHABET: &[u8; 64] =
    b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789-_";

fn base64_with(alphabet: &[u8; 64], bytes: &[u8], pad: bool) -> String {
    let mut encoded = String::new();
    for chunk in bytes.chunks(3) {
        let first = u32::from(chunk[0]);
        let second = chunk.get(1).copied().map_or(0, u32::from);
        let third = chunk.get(2).copied().map_or(0, u32::from);
        let triple = (first << 16) | (second << 8) | third;
        encoded.push(alphabet[(triple >> 18) as usize & 0x3f] as char);
        encoded.push(alphabet[(triple >> 12) as usize & 0x3f] as char);
        if chunk.len() > 1 {
            encoded.push(alphabet[(triple >> 6) as usize & 0x3f] as char);
        } else if pad {
            encoded.push('=');
        }
        if chunk.len() > 2 {
            encoded.push(alphabet[triple as usize & 0x3f] as char);
        } else if pad {
            encoded.push('=');
        }
    }
    encoded
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// `JSON.stringify(value).slice(1, -1)`: the string's own body with quotes escaped, no surrounding quotes.
fn json_escaped(value: &str) -> String {
    let quoted = serde_json::to_string(value).unwrap_or_default();
    quoted
        .strip_prefix('"')
        .and_then(|body| body.strip_suffix('"'))
        .map(str::to_owned)
        .unwrap_or_default()
}

/// The nine encodings senpi masks: raw, JSON-escaped, percent-encoded, form-encoded, base64, unpadded
/// base64, base64url, lowercase hex and uppercase hex.
fn encodings(value: &str) -> Vec<String> {
    let bytes = value.as_bytes();
    let lowercase = hex(bytes);
    vec![
        value.to_owned(),
        json_escaped(value),
        uri_component(value),
        form_component(value),
        base64_with(BASE64_ALPHABET, bytes, true),
        base64_with(BASE64_ALPHABET, bytes, false),
        base64_with(BASE64URL_ALPHABET, bytes, false),
        lowercase.clone(),
        lowercase.to_uppercase(),
    ]
}

#[cfg(test)]
mod tests {
    use super::*;

    // senpi codemode reserved-dispatch.ts `runSecretFill` returns `SecretFillResolution` straight to the
    // cell: `{ok: true, value}` or `{ok: false, code}` (secret-fill/resolvers.ts). The tag is the boolean
    // the browser library tests, so its serialized shape is a wire contract, not a Rust detail.
    #[test]
    fn a_resolution_serializes_to_the_wire_shape_the_cell_expects() {
        assert_eq!(
            serde_json::to_value(SecretFillResolution::Value("493817".into())).unwrap(),
            serde_json::json!({"ok": true, "value": "493817"})
        );
        assert_eq!(
            serde_json::to_value(SecretFillResolution::Refused(
                SecretResolutionCode::NoResolver
            ))
            .unwrap(),
            serde_json::json!({"ok": false, "code": "no_resolver"})
        );
        // A resolver code is one flat string on the wire, not a nested object.
        assert_eq!(
            serde_json::to_value(SecretFillResolution::Refused(
                SecretResolutionCode::Resolver(SecretResolverCode::OriginMismatch)
            ))
            .unwrap(),
            serde_json::json!({"ok": false, "code": "origin_mismatch"})
        );
    }

    #[test]
    fn a_wire_resolution_round_trips_and_rejects_a_malformed_one() {
        for resolution in [
            SecretFillResolution::Value("x".into()),
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable,
            )),
            SecretFillResolution::Refused(SecretResolutionCode::NoResolver),
        ] {
            let wire = serde_json::to_value(&resolution).unwrap();
            let back: SecretFillResolution = serde_json::from_value(wire.clone()).unwrap();
            assert_eq!(back, resolution, "{wire}");
        }
        // An `ok` answer must carry its value; a malformed one is an error, never a silent empty fill.
        assert!(
            serde_json::from_value::<SecretFillResolution>(serde_json::json!({"ok": true}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<SecretFillResolution>(serde_json::json!({"ok": false}))
                .is_err()
        );
        assert!(
            serde_json::from_value::<SecretFillResolution>(
                serde_json::json!({"ok": false, "code": "nonsense"})
            )
            .is_err()
        );
    }

    fn fixed(prefix: &str, answer: SecretResolverAnswer) -> SecretResolverRegistration {
        SecretResolverRegistration {
            prefix: prefix.into(),
            resolve: Arc::new(move |_| {
                let answer = answer.clone();
                Box::pin(async move { Ok(answer) })
            }),
            extension_path: "test".into(),
        }
    }

    fn origin() -> String {
        "https://accounts.example.com".into()
    }

    // senpi secret-resolvers.test.ts: the longest matching prefix answers, and its value is scrubbed
    // before the caller holds it.
    #[tokio::test]
    async fn longest_matching_prefix_answers_and_the_value_is_scrubbed_before_the_caller_holds_it()
    {
        let resolvers = SecretResolvers::new();
        let scrub = FilledSecretScrub::new();
        // The specific prefix registers first, so a last-registered-wins match would answer from the generic one.
        resolvers
            .register(fixed(
                "typevault://mail-otp/",
                SecretResolverAnswer::Value("493817".into()),
            ))
            .unwrap();
        resolvers
            .register(fixed(
                "typevault://",
                SecretResolverAnswer::Refused(SecretResolverCode::NotAllowed),
            ))
            .unwrap();
        let answer = resolvers
            .resolve(
                &SecretFillRequest {
                    reference: "typevault://mail-otp/abc".into(),
                    origin: origin(),
                },
                Some(&scrub),
                None,
            )
            .await;
        assert_eq!(answer, SecretFillResolution::Value("493817".into()));
        assert_eq!(
            scrub.text("code 493817"),
            format!("code {FILLED_SECRET_MASK}")
        );
        assert_eq!(
            resolvers
                .resolve(
                    &SecretFillRequest {
                        reference: "typevault://item/x".into(),
                        origin: origin(),
                    },
                    Some(&scrub),
                    None,
                )
                .await,
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::NotAllowed
            ))
        );
    }

    // senpi: a reference no prefix matches, or the bare prefix itself, is no_resolver.
    #[tokio::test]
    async fn unmatched_reference_and_bare_prefix_are_no_resolver() {
        let resolvers = SecretResolvers::new();
        let scrub = FilledSecretScrub::new();
        resolvers
            .register(fixed(
                "test://code/",
                SecretResolverAnswer::Value("493817".into()),
            ))
            .unwrap();
        for reference in ["unknown://x", "test://code/"] {
            assert_eq!(
                resolvers
                    .resolve(
                        &SecretFillRequest {
                            reference: reference.into(),
                            origin: origin(),
                        },
                        Some(&scrub),
                        None,
                    )
                    .await,
                SecretFillResolution::Refused(SecretResolutionCode::NoResolver)
            );
        }
        assert!(!scrub.is_active());
    }

    // senpi: a prefix registered twice throws, naming the first owner; a malformed or mixed-case prefix throws.
    #[test]
    fn duplicate_prefix_names_the_first_owner_and_malformed_prefixes_are_refused() {
        let resolvers = SecretResolvers::new();
        resolvers
            .register(fixed(
                "test://code/",
                SecretResolverAnswer::Value("x".into()),
            ))
            .unwrap();
        let mut second = fixed("test://code/", SecretResolverAnswer::Value("x".into()));
        second.extension_path = "second".into();
        let error = resolvers.register(second).unwrap_err();
        assert!(
            error.message.contains("already registered by \"test\""),
            "{}",
            error.message
        );
        for prefix in [
            "",
            "test",
            "test:/",
            "test://code",
            "test://co de/",
            "Test://code/",
        ] {
            let mut registration = fixed(prefix, SecretResolverAnswer::Value("x".into()));
            registration.extension_path = "bad".into();
            assert!(
                resolvers.register(registration).is_err(),
                "prefix {prefix:?} must be refused"
            );
        }
    }

    // senpi: an origin that is not a serialized URL origin is not_allowed and the resolver is never asked.
    #[tokio::test]
    async fn an_origin_that_is_not_a_serialized_origin_is_not_allowed_and_never_reaches_the_resolver()
     {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let seen = Arc::clone(&asked);
        let resolvers = SecretResolvers::new();
        resolvers
            .register(SecretResolverRegistration {
                prefix: "test://code/".into(),
                resolve: Arc::new(move |request| {
                    seen.lock().unwrap().push(request.origin.clone());
                    Box::pin(async { Ok(SecretResolverAnswer::Value("493817".into())) })
                }),
                extension_path: "test".into(),
            })
            .unwrap();
        for origin in [
            "https://accounts.example.com/",
            "https://accounts.example.com/login",
            "about:blank",
            "nope",
        ] {
            assert_eq!(
                resolvers
                    .resolve(
                        &SecretFillRequest {
                            reference: "test://code/1".into(),
                            origin: origin.into(),
                        },
                        Some(&FilledSecretScrub::new()),
                        None,
                    )
                    .await,
                SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                    SecretResolverCode::NotAllowed
                ))
            );
        }
        assert!(asked.lock().unwrap().is_empty());
    }

    // senpi: a throwing resolver fails closed as unavailable; no session scrub resolves nothing.
    #[tokio::test]
    async fn a_throwing_resolver_fails_closed_and_no_scrub_resolves_nothing() {
        let resolvers = SecretResolvers::new();
        resolvers
            .register(SecretResolverRegistration {
                prefix: "test://code/".into(),
                resolve: Arc::new(|_| {
                    Box::pin(async { Err(ExtensionFailure::new("boom 493817")) })
                }),
                extension_path: "test".into(),
            })
            .unwrap();
        assert_eq!(
            resolvers
                .resolve(
                    &SecretFillRequest {
                        reference: "test://code/1".into(),
                        origin: origin(),
                    },
                    Some(&FilledSecretScrub::new()),
                    None,
                )
                .await,
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable
            ))
        );
        let resolvers = SecretResolvers::new();
        resolvers
            .register(fixed(
                "test://code/",
                SecretResolverAnswer::Value("493817".into()),
            ))
            .unwrap();
        assert_eq!(
            resolvers
                .resolve(
                    &SecretFillRequest {
                        reference: "test://code/1".into(),
                        origin: origin(),
                    },
                    None,
                    None,
                )
                .await,
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable
            ))
        );
    }

    // A resolver that never answers hits the deadline and is answered `unavailable`, not a hang or a value.
    #[tokio::test]
    async fn a_resolver_that_misses_the_deadline_is_unavailable() {
        let resolvers = SecretResolvers::with_timeout(10);
        resolvers
            .register(SecretResolverRegistration {
                prefix: "test://slow/".into(),
                resolve: Arc::new(|_| Box::pin(std::future::pending())),
                extension_path: "test".into(),
            })
            .unwrap();
        let scrub = FilledSecretScrub::new();
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resolvers.resolve(
                &SecretFillRequest {
                    reference: "test://slow/1".into(),
                    origin: origin(),
                },
                Some(&scrub),
                None,
            ),
        )
        .await
        .expect("resolve must honour its own deadline");
        assert_eq!(
            answer,
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable
            ))
        );
        assert!(!scrub.is_active(), "a timed-out fill records no value");
    }

    // The caller's abort signal ends the wait long before the deadline would: the resolver never answers,
    // the deadline is a minute away, and the aborted signal is already set when the wait starts.
    #[tokio::test]
    async fn an_aborted_caller_is_unavailable() {
        let resolvers = SecretResolvers::with_timeout(60_000);
        resolvers
            .register(SecretResolverRegistration {
                prefix: "test://slow/".into(),
                resolve: Arc::new(|_| Box::pin(std::future::pending())),
                extension_path: "test".into(),
            })
            .unwrap();
        let controller = maho_ai::utils::abort::AbortController::new();
        let signal = controller.signal();
        controller.abort(None);
        let answer = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            resolvers.resolve(
                &SecretFillRequest {
                    reference: "test://slow/1".into(),
                    origin: origin(),
                },
                Some(&FilledSecretScrub::new()),
                Some(signal),
            ),
        )
        .await
        .expect("an aborted caller must not wait for the deadline");
        assert_eq!(
            answer,
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable
            ))
        );
    }

    // senpi filled-secret-scrub.test.ts: each of the nine encodings is masked on its own.
    #[test]
    fn every_encoding_of_a_filled_value_is_masked() {
        let value = "a b\"~?>";
        let bytes = value.as_bytes();
        let forms = [
            value.to_owned(),
            json_escaped(value),
            uri_component(value),
            form_component(value),
            base64_with(BASE64_ALPHABET, bytes, true),
            base64_with(BASE64_ALPHABET, bytes, false),
            base64_with(BASE64URL_ALPHABET, bytes, false),
            hex(bytes),
            hex(bytes).to_uppercase(),
        ];
        let distinct: std::collections::BTreeSet<&String> = forms.iter().collect();
        assert_eq!(
            distinct.len(),
            forms.len(),
            "the nine forms are pairwise distinct"
        );
        let scrub = FilledSecretScrub::new();
        scrub.add(value);
        for form in &forms {
            assert_eq!(
                scrub.text(&format!("<{form}>")),
                format!("<{FILLED_SECRET_MASK}>"),
                "form {form:?}"
            );
        }
    }

    // senpi: a value shorter than four characters is left alone, and a mask never nests.
    #[test]
    fn short_values_are_left_alone_and_the_mask_never_nests() {
        let short = FilledSecretScrub::new();
        short.add("123");
        assert_eq!(short.text("pin 123"), "pin 123");
        let scrub = FilledSecretScrub::new();
        scrub.add("secret");
        let once = scrub.text("the secret is out");
        assert_eq!(once, format!("the {FILLED_SECRET_MASK} is out"));
        assert_eq!(scrub.text(&once), once);
    }

    // senpi: object keys that carry the value are rewritten, keeping their values.
    #[test]
    fn object_keys_that_carry_the_value_are_rewritten() {
        let value = "a b\"~?>";
        let scrub = FilledSecretScrub::new();
        scrub.add(value);
        let mut graph = serde_json::json!({ format!("k-{value}"): { "inner": value } });
        scrub.in_place(&mut graph);
        assert_eq!(
            graph,
            serde_json::json!({ format!("k-{FILLED_SECRET_MASK}"): { "inner": FILLED_SECRET_MASK } })
        );
    }

    // senpi: only an image block's bytes are kept; other fields of the block and look-alike objects are masked.
    #[test]
    fn an_image_blocks_bytes_are_kept_but_its_other_fields_and_look_alikes_are_masked() {
        let value = "a b\"~?>";
        let encoded = base64_with(BASE64_ALPHABET, value.as_bytes(), true);
        let scrub = FilledSecretScrub::new();
        scrub.add(value);
        let mut graph = serde_json::json!({
            "content": [
                {"type": "image", "mimeType": "image/png", "data": encoded, "alt": value},
                {"type": "image", "data": value},
            ]
        });
        scrub.in_place(&mut graph);
        assert_eq!(graph["content"][0]["data"], serde_json::json!(encoded));
        assert_eq!(
            graph["content"][0]["alt"],
            serde_json::json!(FILLED_SECRET_MASK)
        );
        assert_eq!(
            graph["content"][1]["data"],
            serde_json::json!(FILLED_SECRET_MASK)
        );
    }

    // senpi: masking a copy leaves the caller's object untouched.
    #[test]
    fn masked_returns_a_scrubbed_copy_and_leaves_the_callers_object_untouched() {
        let value = "a b\"~?>";
        let scrub = FilledSecretScrub::new();
        scrub.add(value);
        let args = serde_json::json!({ "text": value });
        assert_eq!(
            scrub.masked(&args),
            serde_json::json!({ "text": FILLED_SECRET_MASK })
        );
        assert_eq!(args, serde_json::json!({ "text": value }));
    }

    // senpi#7945 `_handleAgentEvent`: a turn-end event's tool result carries the value in its content, its
    // structured details and the names it added; the event's own copy is the one the transcript sees.
    #[test]
    fn a_turn_end_tool_result_is_scrubbed_in_every_field_it_carries() {
        let value = "sekrit-value";
        let scrub = FilledSecretScrub::new();
        scrub.add(value);
        let mut event = maho_agent::types::AgentEvent::TurnEnd {
            message: maho_agent::types::AgentMessage::Llm(maho_ai::types::Message::User(
                maho_ai::types::UserMessage {
                    content: maho_ai::types::UserContent::Text("plain".into()),
                    timestamp: 0,
                    client_message_id: None,
                    client_turn_id: None,
                    details: None,
                    prompt_cache_breakpoint: None,
                },
            )),
            tool_results: vec![maho_ai::types::ToolResultMessage {
                tool_call_id: "call".into(),
                tool_name: "fill".into(),
                content: vec![maho_ai::types::ContentBlock::Text(
                    maho_ai::types::TextContent {
                        text: format!("typed {value} in"),
                        audience: None,
                        text_signature: None,
                    },
                )],
                details: Some(serde_json::json!({ "echo": value })),
                usage: None,
                nested_calls: None,
                added_tool_names: Some(vec![format!("{value}-tool")]),
                is_error: false,
                timestamp: 1,
            }],
        };
        scrub.scrub_agent_event(&mut event);
        let maho_agent::types::AgentEvent::TurnEnd { tool_results, .. } = event else {
            panic!("still a turn end");
        };
        let result = &tool_results[0];
        assert_eq!(
            result.content,
            vec![maho_ai::types::ContentBlock::Text(
                maho_ai::types::TextContent {
                    text: format!("typed {FILLED_SECRET_MASK} in"),
                    audience: None,
                    text_signature: None,
                }
            )]
        );
        assert_eq!(
            result.details,
            Some(serde_json::json!({ "echo": FILLED_SECRET_MASK }))
        );
        assert_eq!(
            result.added_tool_names,
            Some(vec![format!("{FILLED_SECRET_MASK}-tool")])
        );
        assert!(!result.is_error && result.timestamp == 1);
    }

    #[tokio::test]
    async fn an_already_aborted_caller_never_invokes_a_ready_resolver_or_records_a_secret() {
        let invoked = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let seen = Arc::clone(&invoked);
        let resolvers = SecretResolvers::new();
        resolvers
            .register(SecretResolverRegistration {
                prefix: "test://fast/".into(),
                resolve: Arc::new(move |_| {
                    seen.store(true, std::sync::atomic::Ordering::SeqCst);
                    Box::pin(async { Ok(SecretResolverAnswer::Value("493817".into())) })
                }),
                extension_path: "test".into(),
            })
            .unwrap();
        let controller = maho_ai::utils::abort::AbortController::new();
        controller.abort(None);
        let scrub = FilledSecretScrub::new();
        assert_eq!(
            resolvers
                .resolve(
                    &SecretFillRequest {
                        reference: "test://fast/1".into(),
                        origin: origin(),
                    },
                    Some(&scrub),
                    Some(controller.signal()),
                )
                .await,
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable
            ))
        );
        assert!(!invoked.load(std::sync::atomic::Ordering::SeqCst));
        assert!(!scrub.is_active());
    }

    #[tokio::test]
    async fn a_caller_aborted_during_resolution_fails_closed_without_scrubbing() {
        let controller = maho_ai::utils::abort::AbortController::new();
        let abort_during_resolve = controller.clone();
        let resolvers = SecretResolvers::new();
        resolvers
            .register(SecretResolverRegistration {
                prefix: "test://race/".into(),
                resolve: Arc::new(move |_| {
                    abort_during_resolve.abort(None);
                    Box::pin(async { Ok(SecretResolverAnswer::Value("493817".into())) })
                }),
                extension_path: "test".into(),
            })
            .unwrap();
        let scrub = FilledSecretScrub::new();
        assert_eq!(
            resolvers
                .resolve(
                    &SecretFillRequest {
                        reference: "test://race/1".into(),
                        origin: origin(),
                    },
                    Some(&scrub),
                    Some(controller.signal()),
                )
                .await,
            SecretFillResolution::Refused(SecretResolutionCode::Resolver(
                SecretResolverCode::Unavailable
            ))
        );
        assert!(!scrub.is_active());
    }

    #[test]
    fn register_batch_is_all_or_nothing_on_conflict_and_duplicates() {
        let resolvers = SecretResolvers::new();
        resolvers
            .register(fixed(
                "test://owned/",
                SecretResolverAnswer::Value("x".into()),
            ))
            .unwrap();
        let conflict = resolvers.register_batch(vec![
            fixed("test://fresh/", SecretResolverAnswer::Value("a".into())),
            fixed("test://owned/", SecretResolverAnswer::Value("b".into())),
        ]);
        assert!(conflict.is_err());
        assert!(!resolvers.owns_prefix("test://fresh/"));

        let dup = resolvers.register_batch(vec![
            fixed("test://dup/", SecretResolverAnswer::Value("a".into())),
            fixed("test://dup/", SecretResolverAnswer::Value("b".into())),
        ]);
        assert!(dup.is_err());
        assert!(!resolvers.owns_prefix("test://dup/"));
    }

    #[test]
    fn a_secret_containing_the_mask_is_scrubbed_in_full_without_nesting() {
        for secret in ["pre[secret]post", "[secret]suffix", "prefix[secret]"] {
            let scrub = FilledSecretScrub::new();
            scrub.add(secret);
            let once = scrub.text(&format!("val={secret} ok=[secret]"));
            assert_eq!(
                once,
                format!("val={FILLED_SECRET_MASK} ok={FILLED_SECRET_MASK}"),
                "secret {secret:?}"
            );
            assert_eq!(scrub.text(&once), once, "idempotent for {secret:?}");
        }
    }

    #[test]
    fn serialized_origin_accepts_ipv6_literals_and_rejects_malformed_hosts_and_ports() {
        for valid in [
            "https://accounts.example.com",
            "http://localhost:3000",
            "http://127.0.0.1:8080",
            "http://[::1]",
            "http://[::1]:8443",
            "https://[2001:db8::1]:65535",
        ] {
            assert!(is_serialized_origin(valid), "{valid:?} must be accepted");
        }
        for invalid in [
            "http://a:b:80",
            "https://a..b",
            "https://.example.com",
            "https://example.com.",
            "https://-bad.example.com",
            "https://Accounts.Example.com",
            "http://[2001:DB8::1]",
            "http://example.com:80",
            "https://example.com:443",
            "ws://example.com:80",
            "wss://example.com:443",
            "ftp://example.com:21",
            "http://[::1]:80",
            "https://example.com:0443",
            "https://example.com:65536",
            "https://example.com:",
            "http://[::1]:65536",
            "http://[not-ipv6]",
            "http://[::1]extra",
            "https://accounts.example.com/",
            "null",
        ] {
            assert!(
                !is_serialized_origin(invalid),
                "{invalid:?} must be refused"
            );
        }
    }

    #[test]
    fn system_message_sections_preserve_colliding_masked_keys() {
        let value = "sekrit-493817";
        let encoded = hex(value.as_bytes());
        let scrub = FilledSecretScrub::new();
        scrub.add(value);
        let mut message = maho_ai::types::Message::System(maho_ai::types::SystemMessage {
            content: maho_ai::types::UserContent::Text(format!("sys {value}")),
            stable_prefix: Some(format!("sys {value}")),
            sections: [
                (format!("k-{value}"), Some(format!("first {value}"))),
                (format!("k-{encoded}"), Some(format!("second {encoded}"))),
            ]
            .into_iter()
            .collect(),
            tools_added: Vec::new(),
            tools_removed: Vec::new(),
            timestamp: 0,
        });
        scrub.scrub_llm_message(&mut message);
        let maho_ai::types::Message::System(system) = message else {
            panic!("still a system message");
        };
        assert_eq!(
            system.stable_prefix,
            Some(format!("sys {FILLED_SECRET_MASK}"))
        );
        assert_eq!(system.sections.len(), 2, "{:?}", system.sections);
        assert_eq!(
            system.sections.get(&format!("k-{FILLED_SECRET_MASK}")),
            Some(&Some(format!("first {FILLED_SECRET_MASK}")))
        );
        assert_eq!(
            system.sections.get(&format!("k-{FILLED_SECRET_MASK}#2")),
            Some(&Some(format!("second {FILLED_SECRET_MASK}")))
        );
    }
}
