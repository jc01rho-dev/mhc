//! omo `packages/account-core/src/protocol.ts`: wire schemas (token/grant/credential/device
//! code/limit), the refusal codes and guidance, `ApiRefusal`/`ServiceRefusal`, and
//! `serviceOrigin`/`jsonRequest`.

use std::fmt;
use std::sync::{Arc, LazyLock};

use regex::Regex;
use serde::{Deserialize, Deserializer, Serialize};
use url::Url;

use crate::accounts_gate::{Hint, default_sign_in_route, sign_in_hint};
use crate::credential_owner::CredentialOwner;
use crate::terminal_text::terminal_text;

/// `platformSchema`: the platforms OmO sign-in supports.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Platform {
    Macos,
    Linux,
    Windows,
}

impl Platform {
    pub fn as_str(&self) -> &'static str {
        match self {
            Platform::Macos => "macos",
            Platform::Linux => "linux",
            Platform::Windows => "windows",
        }
    }

    /// `platformSchema`: the enum's members, and nothing else; a value outside them is not a
    /// platform, so there is no fallback member to widen to.
    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "macos" => Some(Platform::Macos),
            "linux" => Some(Platform::Linux),
            "windows" => Some(Platform::Windows),
            _ => None,
        }
    }
}

impl fmt::Display for Platform {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// `SignInError`: a sign-in failure. `retryable` marks failures worth retrying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SignInError {
    pub message: String,
    pub retryable: bool,
}

impl SignInError {
    pub fn new(message: impl Into<String>, retryable: bool) -> Self {
        Self {
            message: message.into(),
            retryable,
        }
    }
}

impl fmt::Display for SignInError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

impl std::error::Error for SignInError {}

/// `RequestFailure`: a request that never got a typed answer. It is a `SignInError` subclass in
/// TS with `retryable = true`, so a transport failure always counts as worth retrying.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RequestFailure {
    pub not_sent: bool,
    pub response_status: Option<u16>,
}

impl RequestFailure {
    pub fn new(not_sent: bool, response_status: Option<u16>) -> Self {
        Self {
            not_sent,
            response_status,
        }
    }

    /// The `SignInError` flag the TS subclass passes at construction: always `true`, so no
    /// caller can build a `RequestFailure` that reads as not worth retrying.
    pub fn retryable(&self) -> bool {
        true
    }
}

impl fmt::Display for RequestFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Unable to complete the service request. Check the connection and retry.")
    }
}

impl std::error::Error for RequestFailure {}

fn nonempty(value: &str) -> bool {
    !value.is_empty()
}

/// `z.string().datetime({ offset: true })`: an RFC 3339 timestamp with offset.
fn valid_timestamp(value: &str) -> bool {
    chrono::DateTime::parse_from_rfc3339(value).is_ok()
}

fn require_nonempty(field: &str, value: &str) -> Result<(), String> {
    if nonempty(value) {
        Ok(())
    } else {
        Err(format!("{field} must be nonempty"))
    }
}

fn require_timestamp(field: &str, value: &str) -> Result<(), String> {
    if valid_timestamp(value) {
        Ok(())
    } else {
        Err(format!("{field} must be an RFC 3339 timestamp with offset"))
    }
}

/// `tokenSchema`.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Token {
    pub access_token: String,
    pub access_token_expires_at: String,
    pub refresh_token: String,
}

/// Never shows either token: a `Token` reaches logs and error reports through `{:?}`.
impl fmt::Debug for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Token")
            .field("access_token", &"<redacted>")
            .field("access_token_expires_at", &self.access_token_expires_at)
            .field("refresh_token", &"<redacted>")
            .finish()
    }
}

impl Token {
    pub fn validate(&self) -> Result<(), String> {
        require_nonempty("accessToken", &self.access_token)?;
        require_timestamp("accessTokenExpiresAt", &self.access_token_expires_at)?;
        require_nonempty("refreshToken", &self.refresh_token)?;
        Ok(())
    }
}

/// The `device` object inside a grant.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceRef {
    pub id: String,
    pub name: String,
}

impl DeviceRef {
    pub fn validate(&self) -> Result<(), String> {
        require_nonempty("device.id", &self.id)?;
        require_nonempty("device.name", &self.name)?;
        Ok(())
    }
}

/// `grantSchema`: a token plus the device it was minted for.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Grant {
    #[serde(flatten)]
    pub token: Token,
    pub device: DeviceRef,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub offline_grant: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owner: Option<CredentialOwner>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub writer_floor: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fresh_authorization_proof: Option<String>,
}

/// The token, the offline grant and the fresh-authorization proof stay hidden.
impl fmt::Debug for Grant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Grant")
            .field("token", &self.token)
            .field("device", &self.device)
            .field(
                "offline_grant",
                &self.offline_grant.as_ref().map(|_| "<redacted>"),
            )
            .field("owner", &self.owner)
            .field("writer_floor", &self.writer_floor)
            .field(
                "fresh_authorization_proof",
                &self
                    .fresh_authorization_proof
                    .as_ref()
                    .map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl Grant {
    pub fn validate(&self) -> Result<(), String> {
        self.token.validate()?;
        self.device.validate()?;
        if let Some(v) = &self.offline_grant {
            require_nonempty("offlineGrant", v)?;
        }
        if let Some(o) = &self.owner {
            o.validate()?;
        }
        if matches!(self.writer_floor, Some(w) if w != 1 && w != 2) {
            return Err("writerFloor must be 1 or 2".to_string());
        }
        if let Some(v) = &self.fresh_authorization_proof {
            require_nonempty("freshAuthorizationProof", v)?;
        }
        Ok(())
    }
}

/// `deviceTokenGrantSchema` (#14032): also names the earlier device a replace sign-in signed
/// out. Never stored.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceTokenGrant {
    #[serde(flatten)]
    pub grant: Grant,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replaced_device_id: Option<String>,
}

impl fmt::Debug for DeviceTokenGrant {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceTokenGrant")
            .field("grant", &self.grant)
            .field("replaced_device_id", &self.replaced_device_id)
            .finish()
    }
}

impl DeviceTokenGrant {
    pub fn validate(&self) -> Result<(), String> {
        self.grant.validate()?;
        if let Some(id) = &self.replaced_device_id {
            require_nonempty("replacedDeviceId", id)?;
        }
        Ok(())
    }
}

/// A present field of any JSON value, `null` included, as `Some`; a missing one stays `None`
/// through `#[serde(default)]`.
fn present_value<'de, D>(deserializer: D) -> Result<Option<serde_json::Value>, D::Error>
where
    D: Deserializer<'de>,
{
    serde_json::Value::deserialize(deserializer).map(Some)
}

/// `nonempty.optional()`: an absent key is `None`, but a present `null` is refused. A plain
/// `Option<String>` would read both as `None`, which is what zod rejects.
fn optional_string<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    String::deserialize(deserializer).map(Some)
}

/// `credentialSchema`: a grant plus the device's private keys.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Credentials {
    #[serde(flatten)]
    pub grant: Grant,
    pub signing_private_key: String,
    pub sealing_private_key: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub refresh_state: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub credential_generation: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account_id: Option<String>,
    /// Preserve even a malformed journal so the owning transaction fails closed without
    /// re-keying. zod's `z.unknown().optional()` keeps a present `null`, so a missing key is
    /// `None` and `null` is `Some(Value::Null)`, written back as `null`.
    #[serde(
        default,
        deserialize_with = "present_value",
        skip_serializing_if = "Option::is_none"
    )]
    pub refresh_attempt: Option<serde_json::Value>,
}

/// Both private keys stay hidden; the grant redacts its own secrets.
impl fmt::Debug for Credentials {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Credentials")
            .field("grant", &self.grant)
            .field("signing_private_key", &"<redacted>")
            .field("sealing_private_key", &"<redacted>")
            // `refreshState` is `z.literal("uncertain")` upstream, but the field is a free
            // string in this struct, so a value that never passed `validate` (deserialized from a
            // store or parsed directly) could be anything. Debug must not print it.
            .field(
                "refresh_state",
                &self.refresh_state.as_ref().map(|_| "<redacted>"),
            )
            .field("credential_generation", &self.credential_generation)
            .field("account_id", &self.account_id)
            .field(
                "refresh_attempt",
                &self.refresh_attempt.as_ref().map(|_| "<redacted>"),
            )
            .finish()
    }
}

impl Credentials {
    pub fn validate(&self) -> Result<(), String> {
        self.grant.validate()?;
        require_nonempty("signingPrivateKey", &self.signing_private_key)?;
        require_nonempty("sealingPrivateKey", &self.sealing_private_key)?;
        if self
            .refresh_state
            .as_deref()
            .is_some_and(|s| s != "uncertain")
        {
            return Err("refreshState must be \"uncertain\"".to_string());
        }
        if let Some(v) = &self.credential_generation {
            require_nonempty("credentialGeneration", v)?;
        }
        if let Some(v) = &self.account_id {
            require_nonempty("accountId", v)?;
        }
        Ok(())
    }
}

fn device_code_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^dc\.[A-Za-z0-9_-]{43}$").expect("static regex"));
    &RE
}

fn user_code_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(r"^[BCDFGHJKLMNPQRSTVWXZ]{4}-[BCDFGHJKLMNPQRSTVWXZ]{4}$").expect("static regex")
    });
    &RE
}

fn matching_code_pattern() -> &'static Regex {
    static RE: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^[0-9]{3} [0-9]{3}$").expect("static regex"));
    &RE
}

/// `deviceCodeSchema`: the codes a device sign-in hands out. `deviceCode` polls the token
/// endpoint and `userCode`/`matchingCode` are shown to a person, so `Debug` prints neither.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DeviceCode {
    pub device_code: String,
    pub user_code: String,
    pub matching_code: String,
    pub verification_uri: String,
    pub expires_at: String,
    pub interval_seconds: u8,
}

impl fmt::Debug for DeviceCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DeviceCode")
            .field("device_code", &"<redacted>")
            .field("user_code", &"<redacted>")
            .field("matching_code", &"<redacted>")
            .field("verification_uri", &self.verification_uri)
            .field("expires_at", &self.expires_at)
            .field("interval_seconds", &self.interval_seconds)
            .finish()
    }
}

impl DeviceCode {
    /// The zod parse: `verificationUri` is replaced by its `terminalText` form before the URL
    /// check, so a service-sent escape sequence never reaches the caller.
    pub fn normalized(mut self) -> Result<Self, String> {
        self.verification_uri = terminal_text(&self.verification_uri);
        self.validate()?;
        Ok(self)
    }

    pub fn validate(&self) -> Result<(), String> {
        if !device_code_pattern().is_match(&self.device_code) {
            return Err("deviceCode must match ^dc\\.[A-Za-z0-9_-]{43}$".to_string());
        }
        if !user_code_pattern().is_match(&self.user_code) {
            return Err("userCode has the wrong shape".to_string());
        }
        if !matching_code_pattern().is_match(&self.matching_code) {
            return Err("matchingCode must be \"ddd ddd\"".to_string());
        }
        if terminal_text(&self.verification_uri) != self.verification_uri {
            return Err(
                "verificationUri holds terminal control text; parse it with normalized()"
                    .to_string(),
            );
        }
        if Url::parse(&self.verification_uri).is_err() {
            return Err("verificationUri must be a URL".to_string());
        }
        require_timestamp("expiresAt", &self.expires_at)?;
        if !(1..=60).contains(&self.interval_seconds) {
            return Err("intervalSeconds must be an integer in 1..=60".to_string());
        }
        Ok(())
    }
}

/// `limitSchema`. The management token is the one thing a refused request must never print, so
/// `Debug` shows only the numbers.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Limit {
    pub reason: String,
    pub management_token: String,
    pub used: u64,
    pub limit: u64,
}

impl fmt::Debug for Limit {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Limit")
            // `reason` is a public `String` and only `validate` narrows it to `device_limit`, so a
            // value that never passed validation is printed as unknown rather than echoed.
            .field(
                "reason",
                &(self.reason == "device_limit").then_some(self.reason.as_str()),
            )
            .field("management_token", &"<redacted>")
            .field("used", &self.used)
            .field("limit", &self.limit)
            .finish()
    }
}

impl Limit {
    pub fn validate(&self) -> Result<(), String> {
        if self.reason != "device_limit" {
            return Err("reason must be \"device_limit\"".to_string());
        }
        require_nonempty("managementToken", &self.management_token)
    }
}

/// `machineDeviceSchema` (#14032): the earlier device a `machine_exists` refusal names.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct MachineDevice {
    #[serde(
        default,
        deserialize_with = "optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_id: Option<String>,
    #[serde(
        default,
        deserialize_with = "optional_string",
        skip_serializing_if = "Option::is_none"
    )]
    pub device_name: Option<String>,
}

impl MachineDevice {
    /// Each field is `nonempty.optional()`: present means nonempty, absent means unnamed.
    pub fn validate(&self) -> Result<(), String> {
        for (field, value) in [
            ("deviceId", &self.device_id),
            ("deviceName", &self.device_name),
        ] {
            if let Some(value) = value {
                require_nonempty(field, value)?;
            }
        }
        Ok(())
    }
}

/// `replaceMismatchSchema` (#14032).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReplaceMismatch {
    pub reason: String,
}

impl ReplaceMismatch {
    pub fn validate(&self) -> Result<(), String> {
        if self.reason != "replace_mismatch" {
            return Err("reason must be \"replace_mismatch\"".to_string());
        }
        Ok(())
    }
}

/// The service resource a refused request named, so a 404 can say what was not found (#14523).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ServiceResource {
    #[serde(rename = "account")]
    Account,
    #[serde(rename = "device")]
    Device,
}

/// The envelope's code and detail as the service sent them. Both are the service's own text: the
/// code is an arbitrary string (a refusal can put a credential in it) and `detail` is any JSON, so
/// `Debug` names only a code mhc already recognizes.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WireRefusal {
    pub code: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<serde_json::Value>,
}

impl fmt::Debug for WireRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let code = RefusalCode::parse(&self.code);
        f.debug_struct("WireRefusal")
            .field(
                "code",
                &(code.as_str() != "unknown").then_some(code.as_str()),
            )
            .field("detail", &self.detail.as_ref().map(|_| "<redacted>"))
            .finish()
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct RefusalContext {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub machine_device: Option<MachineDevice>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub replace_mismatch: Option<bool>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resource: Option<ServiceResource>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wire: Option<WireRefusal>,
}

/// `timestamp.nullable()`: the key must be present, and a present value is `null` or an RFC 3339
/// timestamp with offset. Without `#[serde(default)]` a custom deserializer turns off serde's
/// implicit `Option` default, so a missing key fails the parse as in zod.
fn nullable_timestamp<'de, D>(deserializer: D) -> Result<Option<String>, D::Error>
where
    D: Deserializer<'de>,
{
    match Option::<String>::deserialize(deserializer)? {
        Some(text) if !valid_timestamp(&text) => Err(<D::Error as serde::de::Error>::custom(
            "must be an RFC 3339 timestamp with offset",
        )),
        other => Ok(other),
    }
}

/// A row of `deviceListSchema`: a device of the account, revoked or not.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ListedDevice {
    pub id: String,
    pub name: String,
    #[serde(deserialize_with = "nullable_timestamp")]
    pub revoked_at: Option<String>,
}

/// `deviceListSchema`.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct DeviceList {
    pub devices: Vec<ListedDevice>,
}

impl DeviceList {
    /// The zod schema's checks beyond the shape: nonempty id and name on every row.
    pub fn validate(&self) -> Result<(), String> {
        for device in &self.devices {
            require_nonempty("devices[].id", &device.id)?;
            require_nonempty("devices[].name", &device.name)?;
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "camelCase")]
struct CurrentDeviceRow {
    id: String,
    current: bool,
    #[serde(deserialize_with = "nullable_timestamp")]
    revoked_at: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
struct CurrentDeviceList {
    devices: Vec<CurrentDeviceRow>,
}

/// `currentServiceDevice`: the one unrevoked device the calling token authenticates, or
/// `None` when the list does not name exactly one. The whole list must satisfy
/// `currentDeviceListSchema`, whose rows are `{ id, current, revokedAt }` and do **not** carry the
/// `name` that `deviceListSchema` requires, so a row without `revokedAt`, with an empty id or
/// with a malformed timestamp names no device even beside a good current row.
pub fn current_service_device(body: &serde_json::Value) -> Option<String> {
    let parsed: CurrentDeviceList = serde_json::from_value(body.clone()).ok()?;
    if parsed.devices.iter().any(|d| !nonempty(&d.id)) {
        return None;
    }
    let current: Vec<&CurrentDeviceRow> = parsed.devices.iter().filter(|d| d.current).collect();
    let only = current.first()?;
    if current.len() == 1 && only.revoked_at.is_none() {
        Some(only.id.clone())
    } else {
        None
    }
}

/// `ChooseDevice`: asked which of the account's live (unrevoked) devices to remove so that a
/// sign-in can go on under the device limit; `None` declines and removes nothing.
pub type ChooseDevice = Arc<dyn Fn(&[ListedDevice]) -> Option<String> + Send + Sync>;

/// The closed set of refusal codes; anything else reads as `unknown`.
pub const REFUSAL_CODES: [&str; 22] = [
    "unauthorized",
    "account_deleted",
    "reauth_required",
    "invalid_grant",
    "device_revoked",
    "entitlement_required",
    "authorization_pending",
    "slow_down",
    "access_denied",
    "expired_token",
    "rate_limited",
    "internal",
    "unavailable",
    "forbidden",
    "invalid_request",
    "not_found",
    "client_upgrade_required",
    "writer_floor_mismatch",
    "service_upgrade_required",
    "refresh_recovery_expired",
    "machine_exists",
    "terms_not_accepted",
];

/// A refusal `code`: one of `REFUSAL_CODES`, or `unknown`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RefusalCode(&'static str);

impl RefusalCode {
    pub fn parse(code: &str) -> Self {
        Self(
            REFUSAL_CODES
                .iter()
                .copied()
                .find(|c| *c == code)
                .unwrap_or("unknown"),
        )
    }

    pub fn as_str(&self) -> &'static str {
        self.0
    }
}

/// What a refused request asks of the person; the message keys on this, never on the
/// server's text.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RefusalGuidance {
    SignInAgain,
    Wait,
    ServiceTrouble,
    UpdateOmo,
    AccountDeleted,
    AccountRefused,
    MachineExists,
    AcceptTerms,
}

pub fn refusal_guidance(code: RefusalCode, status: u16) -> RefusalGuidance {
    match code.as_str() {
        "unauthorized" | "reauth_required" | "invalid_grant" | "device_revoked"
        | "expired_token" => RefusalGuidance::SignInAgain,
        "rate_limited" | "slow_down" => RefusalGuidance::Wait,
        "internal" | "unavailable" => RefusalGuidance::ServiceTrouble,
        "invalid_request" | "not_found" => RefusalGuidance::UpdateOmo,
        "account_deleted" => RefusalGuidance::AccountDeleted,
        "machine_exists" => RefusalGuidance::MachineExists,
        "terms_not_accepted" => RefusalGuidance::AcceptTerms,
        "entitlement_required" | "forbidden" | "access_denied" | "authorization_pending" => {
            RefusalGuidance::AccountRefused
        }
        _ => {
            if status == 401 {
                RefusalGuidance::SignInAgain
            } else if status == 429 {
                RefusalGuidance::Wait
            } else if status >= 500 {
                RefusalGuidance::ServiceTrouble
            } else {
                RefusalGuidance::AccountRefused
            }
        }
    }
}

pub fn refusal_message(guidance: RefusalGuidance) -> String {
    match guidance {
        RefusalGuidance::SignInAgain => format!(
            "Your OmO sign-in ended. {}",
            sign_in_hint(Hint::Again, default_sign_in_route())
        ),
        RefusalGuidance::Wait => {
            "OmO accounts got too many requests from this computer. Wait a minute, then try again.".to_string()
        }
        RefusalGuidance::ServiceTrouble => {
            "OmO accounts are having trouble right now. Try again in a few minutes.".to_string()
        }
        RefusalGuidance::UpdateOmo => {
            "This version of omo can't complete that request. Update omo with omo update, then try again.".to_string()
        }
        RefusalGuidance::AccountDeleted => {
            "This OmO account was deleted. Sign in with another account to keep using OmO.".to_string()
        }
        RefusalGuidance::AccountRefused => {
            "OmO accounts refused this request for your account. Check your account and its devices, then try again."
                .to_string()
        }
        RefusalGuidance::MachineExists => {
            "This computer already has an OmO device. Use its existing sign-in, or remove or replace that device on the Devices page of your OmO account, then try again."
                .to_string()
        }
        RefusalGuidance::AcceptTerms => {
            "Your OmO account has not accepted the current Terms. Accept them on your OmO account page, then try again."
                .to_string()
        }
    }
}

/// `ApiRefusal`: a typed refusal. Server messages and unknown codes can contain
/// credentials; never echo either.
#[derive(Clone)]
pub struct ApiRefusal {
    pub message: String,
    pub retryable: bool,
    pub code: RefusalCode,
    pub status: u16,
    pub detail: Option<Limit>,
    pub retry_after: Option<String>,
    pub context: RefusalContext,
}

impl ApiRefusal {
    pub fn new(
        code: &str,
        status: u16,
        detail: Option<Limit>,
        retry_after: Option<String>,
        context: RefusalContext,
    ) -> Self {
        let known = RefusalCode::parse(code);
        Self {
            message: refusal_message(refusal_guidance(known, status)),
            retryable: status == 429 || status >= 500,
            code: known,
            status,
            detail,
            retry_after,
            context,
        }
    }

    /// The earlier device a `machine_exists` refusal names; empty when the service names none.
    pub fn machine_device(&self) -> MachineDevice {
        self.context.machine_device.clone().unwrap_or_default()
    }

    pub fn replace_mismatch(&self) -> bool {
        self.context.replace_mismatch == Some(true)
    }

    pub fn wire(&self) -> Option<&WireRefusal> {
        self.context.wire.as_ref()
    }

    /// `retryDelay`: the retry-after as a delay in ms, clamped to [fallback, 60_000].
    ///
    /// Seconds too large for `u64` saturate (TS multiplies to a huge number that the 60 s cap
    /// then bounds); an HTTP-date is the RFC 9110 IMF-fixdate form (RFC 2822 parser), with
    /// RFC 3339 also accepted like `Date.parse`. The bound is `min(60_000, max(fallback,
    /// delay))` as in TS, so a fallback above 60 s never panics.
    pub fn retry_delay(&self, now_ms: i64, fallback_ms: i64) -> i64 {
        let delay = self
            .retry_after
            .as_deref()
            .map(str::trim)
            .and_then(|raw| {
                if !raw.is_empty() && raw.bytes().all(|b| b.is_ascii_digit()) {
                    let seconds = raw.parse::<u64>().unwrap_or(u64::MAX);
                    Some(i64::try_from(seconds.saturating_mul(1000)).unwrap_or(i64::MAX))
                } else {
                    chrono::DateTime::parse_from_rfc2822(raw)
                        .or_else(|_| chrono::DateTime::parse_from_rfc3339(raw))
                        .ok()
                        .map(|at| at.timestamp_millis().saturating_sub(now_ms))
                }
            })
            .unwrap_or(fallback_ms);
        delay.max(fallback_ms).min(60_000)
    }
}

impl fmt::Display for ApiRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.message)
    }
}

/// Shows what the refusal is and never the management token, the `Retry-After` text or the
/// service's own code and detail, which the TS class keeps in private fields.
impl fmt::Debug for ApiRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ApiRefusal")
            .field("code", &self.code)
            .field("status", &self.status)
            .field("retryable", &self.retryable)
            .finish_non_exhaustive()
    }
}

impl std::error::Error for ApiRefusal {}

/// `ServiceRefusal`: a caught service error as plain data.
#[derive(Clone, PartialEq, Eq)]
pub struct ServiceRefusal {
    pub status: Option<u16>,
    pub code: Option<String>,
    pub detail: Option<serde_json::Value>,
    pub retry_after_seconds: Option<u64>,
}

impl std::fmt::Debug for ServiceRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        // Same rule as `WireRefusal`: print only a code mhc recognizes, since the service's
        // code is arbitrary text and the refusal body is whatever the service sent.
        let code = self.code.as_deref().map(RefusalCode::parse);
        f.debug_struct("ServiceRefusal")
            .field("status", &self.status)
            .field(
                "code",
                &code
                    .as_ref()
                    .filter(|c| c.as_str() != "unknown")
                    .map(RefusalCode::as_str),
            )
            .field("detail", &self.detail.as_ref().map(|_| "<redacted>"))
            .field("retry_after_seconds", &self.retry_after_seconds)
            .finish()
    }
}

pub fn service_refusal(error: &(dyn std::error::Error + 'static)) -> Option<ServiceRefusal> {
    if let Some(f) = error.downcast_ref::<RequestFailure>() {
        return Some(ServiceRefusal {
            status: f.response_status,
            code: None,
            detail: None,
            retry_after_seconds: None,
        });
    }
    let r = error.downcast_ref::<ApiRefusal>()?;
    Some(ServiceRefusal {
        status: Some(r.status),
        code: Some(
            r.wire()
                .map(|w| w.code.clone())
                .unwrap_or_else(|| r.code.as_str().to_string()),
        ),
        detail: r.wire().and_then(|w| w.detail.clone()),
        retry_after_seconds: r
            .retry_after
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty() && s.bytes().all(|b| b.is_ascii_digit()))
            .and_then(|s| s.parse().ok()),
    })
}

/// What `parseReply` reads a reply as (`z.ZodType<T>`): the shape serde deserializes, then the
/// refinements and transforms zod runs on it.
pub trait ReplySchema: serde::de::DeserializeOwned {
    fn checked(self) -> Result<Self, String>;
}

impl ReplySchema for Token {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

impl ReplySchema for Grant {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

impl ReplySchema for DeviceTokenGrant {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

impl ReplySchema for Credentials {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

impl ReplySchema for Limit {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

impl ReplySchema for DeviceList {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

impl ReplySchema for DeviceCode {
    fn checked(self) -> Result<Self, String> {
        self.normalized()
    }
}

impl ReplySchema for MachineDevice {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

impl ReplySchema for ReplaceMismatch {
    fn checked(self) -> Result<Self, String> {
        self.validate()?;
        Ok(self)
    }
}

/// `parseReply`: a reply that fails its schema is one `SignInError` that names nothing the
/// service sent.
pub fn parse_reply<T: ReplySchema>(value: &serde_json::Value) -> Result<T, SignInError> {
    serde_json::from_value::<T>(value.clone())
        .ok()
        .and_then(|reply| reply.checked().ok())
        .ok_or_else(|| SignInError::new("The service returned an invalid response.", false))
}

/// `serviceOrigin`: HTTPS origins only, or `http://127.0.0.1:<port>` for local testing.
pub fn service_origin(value: &str) -> Result<String, SignInError> {
    let url = Url::parse(value).map_err(|_| SignInError::new("Invalid service URL.", false))?;
    let loopback =
        url.scheme() == "http" && url.host_str() == Some("127.0.0.1") && url.port().is_some();
    if (url.scheme() != "https" && !loopback)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || url.path() != "/"
    {
        return Err(SignInError::new(
            "Service URLs must be HTTPS origins, or http://127.0.0.1:<port> for local testing.",
            false,
        ));
    }
    Ok(url.origin().ascii_serialization())
}

/// `jsonRequest`: the `RequestInit` of a POST that carries a JSON body.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct JsonRequest {
    pub method: &'static str,
    pub headers: Vec<(String, String)>,
    pub body: String,
}

pub fn json_request(body: &serde_json::Value) -> JsonRequest {
    JsonRequest {
        method: "POST",
        headers: vec![("content-type".to_string(), "application/json".to_string())],
        body: body.to_string(),
    }
}
