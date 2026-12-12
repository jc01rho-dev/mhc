//! `mhc sync enable`: turns memory sync on for this device, and on a first device creates the
//! account's recovery phrase.
//!
//! The phrase half is the fork's first port of omo's `enable-phrase.ts` (#13335, #14433): the
//! service floor is read fresh from the service's own `accepts_phrase_keys` before any word
//! exists, the words are shown and confirmed on the controlling terminal only, and nothing is
//! switched on before the person confirms. When the service names devices that must update first,
//! the refusal carries their labels so the CLI can say which ones.
//! Source: packages/omo-native/sync-cli.ts (`enable`), packages/memory-core/src/sync/account/
//! {enable.ts,enable-phrase.ts} and packages/memory-core/src/sync/genesis/{phrase-gate.ts,
//! phrase-bridge.ts}.

use std::io::{BufRead, IsTerminal, Write};

use memory_core::sync::{
    account::{
        enable::{EnableOutcome, enable_sync},
        http::PhraseKeyBlocker,
    },
    crypto::{
        parse::{Principal, RecoveryKey, Survivable},
        signatures::canonical,
    },
    genesis::{
        build::build_genesis,
        intent_store::{
            genesis_intent_location, load_genesis_intent, phrase_marker_place, store_genesis_intent,
        },
        phrase_gate::{PhraseGate, PhraseGateRefusal, ServiceFloor, phrase_creation_refusal},
        phrase_marker::{
            GenesisPhraseFacts, GenesisPhraseState, delete_phrase_genesis_marker,
            genesis_phrase_state, write_phrase_genesis_marker,
        },
        prepare::prepare_genesis,
        types::{GenesisBootstrap, GenesisCapabilities, GenesisCountersignPayload},
    },
    keyring_port::DeviceKeyring,
    recovery::{
        key_material::{EpochMaterial, WrapAddress, seal_wrap},
        phrase::{
            RecoveryPhrase, TypedPhrase, confirmation_matches, confirmation_positions,
            derive_phrase_keys,
        },
    },
};

use crate::sync_context::SyncContext;

/// What `mhc sync enable` answers.
#[derive(Debug, PartialEq, Eq)]
pub enum EnableVerbOutcome {
    /// Sync is on for this device; `created` when this device made the account's genesis now.
    Joined {
        created: bool,
    },
    JoinRequired,
    MethodRequired {
        methods: Vec<EnableMethod>,
    },
    PasskeyUnavailable,
    PhraseUnavailable {
        reason: PhraseGateRefusal,
        devices: Vec<PhraseKeyBlocker>,
    },
    Cancelled,
    InProgress,
    AcknowledgeRequired,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EnableMethod {
    Passkey,
    Phrase,
}

impl EnableVerbOutcome {
    /// The outcome is a failure (the verb exits 1) rather than a state of the device.
    pub fn is_refusal(&self) -> bool {
        matches!(
            self,
            Self::InProgress
                | Self::Cancelled
                | Self::PasskeyUnavailable
                | Self::PhraseUnavailable { .. }
                | Self::AcknowledgeRequired
        )
    }
}

/// The protected surface a recovery phrase is shown on and confirmed from. Only the controlling
/// terminal is ever passed here; nothing writes words to stdout, stderr or a log.
pub trait PhraseSurface {
    /// Shows the words, hidden until the person asks to see them; false means cancelled.
    fn show(&mut self, phrase: &RecoveryPhrase) -> std::io::Result<bool>;
    /// Asks for the words at these 1-based positions; `None` means cancelled.
    fn confirm(&mut self, positions: &[usize]) -> std::io::Result<Option<TypedPhrase>>;
}

/// One enable run: what it reads from and what it may write to.
pub struct EnableInput<'a> {
    pub context: &'a SyncContext,
    /// Absent when this process has no controlling terminal.
    pub surface: Option<&'a mut dyn PhraseSurface>,
    /// How the first device creates the account's recovery key; `None` asks.
    pub method: Option<EnableMethod>,
}

/// Turns sync on through [`enable_sync`], then creates the first device's phrase genesis when the
/// account has none yet.
pub async fn run_enable(input: EnableInput<'_>) -> Result<EnableVerbOutcome, String> {
    let context = input.context;
    let chain = context.account_http();
    let pairing =
        memory_core::sync::account::pairing_http::create_pairing_http(context.account_http());
    let outcome = enable_sync(
        &context.account,
        &context.service_device_id,
        context.keyring.clone(),
        &context.pin_dir,
        chain.clone(),
        &pairing,
    )
    .await
    .map_err(|error| format!("mhc sync enable: {error}"))?;
    match outcome {
        EnableOutcome::Joined => Ok(EnableVerbOutcome::Joined { created: false }),
        EnableOutcome::JoinRequired => Ok(EnableVerbOutcome::JoinRequired),
        EnableOutcome::NeedsFirstDevice => first_device(input, &chain, &pairing).await,
    }
}

fn place_of(
    context: &SyncContext,
) -> memory_core::sync::genesis::phrase_marker::PhraseGenesisPlace {
    phrase_marker_place(
        &genesis_intent_location(
            &context.pin_dir,
            &context.account,
            &context.keyring.principal().id,
        ),
        &context.account,
    )
}

/// The first-device half: the phrase gate, the marker, the intent and the signed genesis append.
async fn first_device(
    input: EnableInput<'_>,
    chain: &memory_core::sync::account::http::AccountHttp,
    pairing: &memory_core::sync::account::pairing_http::PairingHttp,
) -> Result<EnableVerbOutcome, String> {
    let context = input.context;
    let place = place_of(context);
    let location = genesis_intent_location(
        &context.pin_dir,
        &context.account,
        &context.keyring.principal().id,
    );
    let intent = load_genesis_intent(&location).map_err(|error| error.to_string())?;
    let pinned = match memory_core::sync::crypto::trust_pin::load_trust_anchor(
        &context.pin_dir,
        &context.account,
    ) {
        Ok(memory_core::sync::crypto::trust_pin::PinLoad::Loaded { anchor }) => {
            Some(anchor.genesis_digest().to_owned())
        }
        Ok(memory_core::sync::crypto::trust_pin::PinLoad::Refused { .. }) => None,
        Err(error) => return Err(format!("mhc sync enable: {error}")),
    };
    let keys = chain
        .list_keys()
        .await
        .map_err(|error| format!("mhc sync enable: {error}"))?
        .ok_or("mhc sync enable: the service returned a malformed key list")?;
    let chain_empty = keys.is_empty() && pinned.is_none();
    match genesis_phrase_state(
        &place,
        &GenesisPhraseFacts {
            intent_present: intent.is_some(),
            pinned_genesis_digest: pinned.as_deref(),
            chain_empty,
        },
    )
    .map_err(|error| format!("mhc sync enable: {error}"))?
    {
        GenesisPhraseState::Saved => {
            delete_phrase_genesis_marker(&place)
                .map_err(|error| format!("mhc sync enable: {error}"))?;
        }
        GenesisPhraseState::Void | GenesisPhraseState::Unresolved => {
            return Ok(EnableVerbOutcome::AcknowledgeRequired);
        }
        GenesisPhraseState::None => {}
    }
    if !chain_empty {
        // The account already has a chain: this device joins it, and no phrase is ever shown.
        return Ok(EnableVerbOutcome::JoinRequired);
    }
    let Some(mut surface) = input.surface else {
        return Ok(EnableVerbOutcome::PhraseUnavailable {
            reason: PhraseGateRefusal::Disabled,
            devices: Vec::new(),
        });
    };
    let Some(method) = input.method else {
        return Ok(EnableVerbOutcome::MethodRequired {
            methods: vec![EnableMethod::Phrase],
        });
    };
    match method {
        EnableMethod::Passkey => Ok(EnableVerbOutcome::PasskeyUnavailable),
        EnableMethod::Phrase => {
            create_phrase_genesis(context, chain, pairing, surface.as_mut()).await
        }
    }
}

/// The service floor this ceremony read, fresh: the service's own `accepts_phrase_keys` and the
/// devices it names as needing an update.
async fn read_floor(
    chain: &memory_core::sync::account::http::AccountHttp,
) -> (ServiceFloor, Vec<PhraseKeyBlocker>) {
    let state = chain.state().await.ok().flatten();
    let blockers = state
        .as_ref()
        .map(|state| state.phrase_key_blockers.clone())
        .unwrap_or_default();
    let floor = match state {
        Some(state) if state.accepts_phrase_keys => ServiceFloor::On,
        Some(_) => ServiceFloor::Off,
        None => ServiceFloor::Unknown,
    };
    (floor, blockers)
}

async fn create_phrase_genesis(
    context: &SyncContext,
    chain: &memory_core::sync::account::http::AccountHttp,
    pairing: &memory_core::sync::account::pairing_http::PairingHttp,
    surface: &mut dyn PhraseSurface,
) -> Result<EnableVerbOutcome, String> {
    let (floor, devices) = read_floor(chain).await;
    let gate = PhraseGate {
        enabled: true,
        service_floor: floor,
    };
    if let Some(reason) = phrase_creation_refusal(Some(&gate), floor) {
        return Ok(EnableVerbOutcome::PhraseUnavailable { reason, devices });
    }
    let place = place_of(context);
    let location = genesis_intent_location(
        &context.pin_dir,
        &context.account,
        &context.keyring.principal().id,
    );
    let started_at = memory_core::support::time::now_millis();
    write_phrase_genesis_marker(
        &place,
        &memory_core::sync::genesis::phrase_marker::PhraseGenesisMarker {
            version: 1,
            account: context.account.clone(),
            started_at,
            genesis_digest: None,
        },
    )
    .map_err(|error| format!("mhc sync enable: {error}"))?;
    let phrase = RecoveryPhrase::generate().map_err(|error| format!("mhc sync enable: {error}"))?;
    let shown = surface
        .show(&phrase)
        .map_err(|error| format!("mhc sync enable: {error}"))?;
    if !shown {
        return cancel(&place);
    }
    let mut confirmed = false;
    while !confirmed {
        let positions = confirmation_positions(24);
        let Some(answer) = surface
            .confirm(&positions)
            .map_err(|error| format!("mhc sync enable: {error}"))?
        else {
            return cancel(&place);
        };
        confirmed = confirmation_matches(&phrase, &positions, &answer);
    }
    let nonce = random_bytes::<32>()?;
    let keys = derive_phrase_keys(&phrase, &context.account, &nonce).map_err(|error| {
        format!("mhc sync enable: the recovery phrase could not derive its keys ({error})")
    })?;
    let epoch_key = random_bytes::<32>()?;
    let bootstrap = GenesisBootstrap {
        account: context.account.clone(),
        custody_nonce: {
            use base64::Engine as _;
            base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<16>()?)
        },
        first_device: principal_of(context.keyring.as_ref()),
        recovery_key: RecoveryKey {
            credential_id: {
                use base64::Engine as _;
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(random_bytes::<16>()?)
            },
            rp_id: memory_core::sync::crypto::recovery_kind::PHRASE_RECOVERY_RP_ID.into(),
            enrollment_nonce: {
                use base64::Engine as _;
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(&nonce)
            },
            sealing_public_key: keys.public_key_text().0,
            signing_public_key: keys.public_key_text().1,
            survivable: Survivable::Phrase,
        },
    };
    let capabilities = PhraseCapabilities {
        epoch_key,
        sign_seed: keys.sign_seed().to_vec(),
    };
    let prepared = prepare_genesis(&bootstrap, &capabilities)
        .map_err(|error| format!("mhc sync enable: {error}"))?;
    let (append, digest) = build_genesis(&context.account, context.keyring.as_ref(), &prepared)
        .map_err(|error| format!("mhc sync enable: {error}"))?;
    write_phrase_genesis_marker(
        &place,
        &memory_core::sync::genesis::phrase_marker::PhraseGenesisMarker {
            version: 1,
            account: context.account.clone(),
            started_at,
            genesis_digest: Some(digest.clone()),
        },
    )
    .map_err(|error| format!("mhc sync enable: {error}"))?;
    let intent = serde_json::json!({
        "version": 1,
        "account": context.account,
        "serviceOrigin": context.service_origin,
        "serviceDeviceId": context.service_device_id,
        "syncPrincipal": context.keyring.principal().id,
        "genesisDigest": digest,
        "request": serde_json::to_value(&append).map_err(|error| error.to_string())?,
    });
    if store_genesis_intent(&location, &intent).is_err() {
        return Ok(EnableVerbOutcome::InProgress);
    }
    pairing
        .set_account_sync(true)
        .await
        .map_err(|error| format!("mhc sync enable: {error}"))?;
    memory_core::sync::account::device_switch::turn_device_sync_on(
        pairing,
        &context.service_device_id,
        &context.pin_dir,
        &context.account,
    )
    .await
    .map_err(|error| format!("mhc sync enable: {error}"))?;
    match chain.append_genesis(&append).await {
        Ok(Ok(_seq)) => {
            delete_phrase_genesis_marker(&place)
                .map_err(|error| format!("mhc sync enable: {error}"))?;
            Ok(EnableVerbOutcome::Joined { created: true })
        }
        Ok(Err(_refusal)) => {
            // The service refused the genesis: the device switch goes back off and the phrase
            // the person saw never became the account's key.
            pairing
                .set_device_sync(&context.service_device_id, false)
                .await
                .map_err(|error| format!("mhc sync enable: {error}"))?;
            let (_, devices) = read_floor(chain).await;
            Ok(EnableVerbOutcome::PhraseUnavailable {
                reason: PhraseGateRefusal::ServiceFloorOff,
                devices,
            })
        }
        Err(error) => Err(format!("mhc sync enable: {error}")),
    }
}

fn cancel(
    place: &memory_core::sync::genesis::phrase_marker::PhraseGenesisPlace,
) -> Result<EnableVerbOutcome, String> {
    delete_phrase_genesis_marker(place).map_err(|error| format!("mhc sync enable: {error}"))?;
    Ok(EnableVerbOutcome::Cancelled)
}

fn principal_of(keyring: &dyn DeviceKeyring) -> Principal {
    let keys = keyring.public_keys();
    Principal {
        kind: "device".into(),
        id: keyring.principal().id,
        sealing_public_key: keys.sealing,
        signing_public_key: keys.signing,
    }
}

fn random_bytes<const N: usize>() -> Result<[u8; N], String> {
    use aws_lc_rs::rand::{SecureRandom, SystemRandom};
    let mut bytes = [0; N];
    SystemRandom::new()
        .fill(&mut bytes)
        .map_err(|_| "mhc sync enable: no entropy".to_owned())?;
    Ok(bytes)
}

/// The phrase ceremony's native capabilities: it seals with its own epoch key and countersigns
/// with the recovery signing seed derived from the phrase. Both stay here, and the seed is
/// overwritten on drop.
struct PhraseCapabilities {
    epoch_key: [u8; 32],
    sign_seed: Vec<u8>,
}

impl Drop for PhraseCapabilities {
    fn drop(&mut self) {
        use zeroize::Zeroize;
        self.epoch_key.zeroize();
        self.sign_seed.zeroize();
    }
}

impl GenesisCapabilities for PhraseCapabilities {
    fn seal(
        &self,
        address: &WrapAddress<'_>,
        sealing_public_key: &str,
    ) -> Result<String, memory_core::sync::genesis::types::GenesisBuildError> {
        let material = EpochMaterial {
            epoch: 1,
            current: zeroize::Zeroizing::new(self.epoch_key.to_vec()),
            history: Vec::new(),
        };
        seal_wrap(address, sealing_public_key, &material)
            .map(|entry| entry.wrap)
            .map_err(|error| {
                memory_core::sync::genesis::types::GenesisBuildError::Capability(error.to_string())
            })
    }

    fn countersign(
        &self,
        payload: &GenesisCountersignPayload,
    ) -> Result<String, memory_core::sync::genesis::types::GenesisBuildError> {
        let value = serde_json::json!({
            "t": payload.t,
            "account": payload.account,
            "custody_root": payload.custody_root,
            "predecessor": payload.predecessor,
            "wraps_digest": payload.wraps_digest,
        });
        let bytes = canonical(&value)
            .map_err(|_| memory_core::sync::genesis::types::GenesisBuildError::BadCountersign)?;
        use aws_lc_rs::signature::{Ed25519KeyPair, KeyPair};
        let key = Ed25519KeyPair::from_seed_unchecked(&self.sign_seed)
            .map_err(|_| memory_core::sync::genesis::types::GenesisBuildError::BadCountersign)?;
        let framed = [payload.t.as_bytes(), &[0], &bytes].concat();
        let signature = key
            .try_sign(&framed)
            .map_err(|_| memory_core::sync::genesis::types::GenesisBuildError::BadCountersign)?;
        use base64::Engine as _;
        Ok(base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(signature.as_ref()))
    }
}

/// The controlling terminal: words go there and nowhere else. Absent under an agent harness, CI
/// or a redirect, which is why the verb checks it before doing anything.
pub struct ControllingTerminal;

impl PhraseSurface for ControllingTerminal {
    fn show(&mut self, phrase: &RecoveryPhrase) -> std::io::Result<bool> {
        let mut terminal = open_terminal()?;
        writeln!(
            terminal,
            "Your recovery phrase is 24 words. Write it down and keep it somewhere safe."
        )?;
        write!(terminal, "Show the words now? [y/N] ")?;
        terminal.flush()?;
        let mut answer = String::new();
        std::io::BufReader::new(&terminal).read_line(&mut answer)?;
        if !matches!(answer.trim().to_ascii_lowercase().as_str(), "y" | "yes") {
            return Ok(false);
        }
        for (index, word) in phrase.reveal().iter().enumerate() {
            writeln!(terminal, "{:>2}. {word}", index + 1)?;
        }
        terminal.flush()?;
        Ok(true)
    }

    fn confirm(&mut self, positions: &[usize]) -> std::io::Result<Option<TypedPhrase>> {
        let mut terminal = open_terminal()?;
        let mut words = Vec::new();
        for position in positions {
            write!(terminal, "Word {position}: ")?;
            terminal.flush()?;
            let mut word = String::new();
            if std::io::BufReader::new(&terminal).read_line(&mut word)? == 0 {
                return Ok(None);
            }
            let word = word.trim();
            if word.is_empty() {
                return Ok(None);
            }
            words.push(word.to_owned());
        }
        Ok(Some(TypedPhrase::new(words.join(" "))))
    }
}

#[cfg(unix)]
fn open_terminal() -> std::io::Result<std::fs::File> {
    std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .open("/dev/tty")
}

#[cfg(not(unix))]
fn open_terminal() -> std::io::Result<std::fs::File> {
    std::fs::File::options()
        .read(true)
        .write(true)
        .open("CONIN$")
}

/// Whether a person could be shown a phrase here: an interactive terminal to open, and no agent
/// harness or CI marker in the environment.
pub fn phrase_surface_available(env: &crate::sync_context::SyncEnv) -> bool {
    let harness = [
        "CLAUDECODE",
        "CLAUDE_CODE",
        "CURSOR_AGENT",
        "CODEX_SANDBOX",
        "GEMINI_CLI",
        "OMO_AGENT",
        "SENPI",
        "CI",
    ]
    .iter()
    .any(|key| {
        env.get(*key)
            .is_some_and(|value| !value.is_empty() && value != "0")
    });
    !harness && (std::io::stdin().is_terminal() || std::io::stdout().is_terminal())
}

/// A phrase created with an intent already stored is a concurrent ceremony: another process is
/// between storing its intent and appending it.
pub fn in_progress_phrase(
    place: &memory_core::sync::genesis::phrase_marker::PhraseGenesisPlace,
) -> std::io::Result<bool> {
    memory_core::sync::genesis::phrase_marker::genesis_lock_held_by_live_owner(place)
}

/// The person runs the verb from a terminal; an agent harness or a redirect never sees words.
pub const RUN_IT_YOURSELF: &str = "Run `mhc sync enable` yourself in a terminal.";
const DESKTOP_SETUP: &str =
    "To set up your first device, use the OmO desktop app on a device that supports passkey setup.";
const CANCELLED: &str = "Turning on memory sync was cancelled. Nothing was saved.";
const CEREMONY_RUNNING: &str = "Another OmO window or terminal on this device is in the middle of a recovery setup. Finish or cancel it there, then run `mhc sync enable` again.";
const JOIN_PENDING: &str = "Approve this device from a device that already syncs, or use the desktop app. Then run `mhc sync status` to check it joined.";
const ENABLE_USAGE: &str = "usage: mhc sync enable\n\n  Turns memory sync on for this device. On your account's first device it creates the\n  account's recovery phrase on this terminal.";

/// The line naming a device the service says must update before a phrase key is accepted (#14433).
pub fn update_device_first(label: &str) -> String {
    format!(
        "Update OmO on {label} first (it is older than 5.1.74), then run `mhc sync enable` again."
    )
}

/// The lines one enable answer prints and its exit code. `surface` says whether a phrase could
/// have been shown here, so a refused surface asks the person to run the verb themselves.
pub fn enable_report(
    outcome: &EnableVerbOutcome,
    surface: bool,
) -> (Vec<String>, Vec<String>, i32) {
    let unsupported = crate::exit::RemoteExit::Unavailable.code();
    match outcome {
        EnableVerbOutcome::Joined { .. } => (
            vec!["Memory sync is on for this device.".to_owned()],
            Vec::new(),
            crate::exit::RemoteExit::Ok.code(),
        ),
        EnableVerbOutcome::JoinRequired => (
            vec![JOIN_PENDING.to_owned()],
            Vec::new(),
            crate::exit::RemoteExit::Ok.code(),
        ),
        EnableVerbOutcome::InProgress => (
            Vec::new(),
            vec![CEREMONY_RUNNING.to_owned()],
            crate::exit::RemoteExit::Failed.code(),
        ),
        EnableVerbOutcome::Cancelled => (
            Vec::new(),
            vec![CANCELLED.to_owned()],
            crate::exit::RemoteExit::Failed.code(),
        ),
        EnableVerbOutcome::PhraseUnavailable { reason, devices } => {
            let errors = if !devices.is_empty() {
                devices
                    .iter()
                    .map(|device| update_device_first(&device.label))
                    .collect()
            } else if !surface {
                vec![RUN_IT_YOURSELF.to_owned()]
            } else {
                vec![match reason {
                    PhraseGateRefusal::Disabled => {
                        format!("Recovery phrase setup is disabled in this CLI. {DESKTOP_SETUP}")
                    }
                    PhraseGateRefusal::ServiceFloorOff => "OmO could not confirm that the service accepts recovery phrases for this account. First-device setup stopped. Try again later.".to_owned(),
                }]
            };
            (Vec::new(), errors, unsupported)
        }
        EnableVerbOutcome::MethodRequired { .. }
        | EnableVerbOutcome::PasskeyUnavailable
        | EnableVerbOutcome::AcknowledgeRequired => (
            Vec::new(),
            vec![format!(
                "Recovery setup is unavailable in this CLI. {DESKTOP_SETUP}"
            )],
            unsupported,
        ),
    }
}

/// Runs `mhc sync enable <args>` over a signed-in context; the process exit code.
pub async fn run_enable_verb(
    ctx: &crate::context::RemoteContext,
    context: &SyncContext,
    args: &[String],
) -> i32 {
    if args.iter().any(|arg| crate::usage::is_help_flag(arg)) {
        ctx.out(ENABLE_USAGE);
        return crate::exit::RemoteExit::Ok.code();
    }
    if let Some(other) = args.first() {
        ctx.err(&format!("mhc sync enable: unknown argument {other}"));
        ctx.err(ENABLE_USAGE);
        return crate::exit::RemoteExit::Usage.code();
    }
    let env: crate::sync_context::SyncEnv = maho_core::config::current_env().into_iter().collect();
    let available = phrase_surface_available(&env);
    let mut terminal = ControllingTerminal;
    let surface: Option<&mut dyn PhraseSurface> =
        if available { Some(&mut terminal) } else { None };
    let outcome = match run_enable(EnableInput {
        context,
        surface,
        // Creation follows the service's own accepts_phrase_keys answer alone (#14432, #14433).
        method: Some(EnableMethod::Phrase),
    })
    .await
    {
        Ok(outcome) => outcome,
        Err(error) => {
            ctx.err(&error);
            return crate::exit::RemoteExit::Failed.code();
        }
    };
    let (lines, errors, code) = enable_report(&outcome, available);
    for line in lines {
        ctx.out(&line);
    }
    for line in errors {
        ctx.err(&line);
    }
    code
}

#[cfg(test)]
mod tests {
    use super::*;

    fn blocker(label: &str) -> PhraseKeyBlocker {
        PhraseKeyBlocker {
            label: label.into(),
            kind: "device".into(),
            platform: "linux".into(),
            last_sync_at: String::new(),
        }
    }

    #[test]
    fn a_floor_naming_devices_says_which_device_to_update_first() {
        let outcome = EnableVerbOutcome::PhraseUnavailable {
            reason: PhraseGateRefusal::ServiceFloorOff,
            devices: vec![blocker("laptop"), blocker("desk")],
        };
        let (lines, errors, code) = enable_report(&outcome, true);
        assert!(lines.is_empty());
        assert_eq!(
            errors,
            vec![update_device_first("laptop"), update_device_first("desk")]
        );
        assert_eq!(code, crate::exit::RemoteExit::Unavailable.code());
    }

    #[test]
    fn a_floor_without_devices_and_no_terminal_asks_the_person_to_run_it() {
        let outcome = EnableVerbOutcome::PhraseUnavailable {
            reason: PhraseGateRefusal::Disabled,
            devices: Vec::new(),
        };
        let (_, errors, _) = enable_report(&outcome, false);
        assert_eq!(errors, vec![RUN_IT_YOURSELF.to_owned()]);
    }

    #[test]
    fn a_joined_device_reports_sync_on_and_exits_zero() {
        let (lines, errors, code) =
            enable_report(&EnableVerbOutcome::Joined { created: true }, true);
        assert_eq!(lines.len(), 1);
        assert!(errors.is_empty());
        assert_eq!(code, crate::exit::RemoteExit::Ok.code());
    }

    #[test]
    fn the_surface_is_refused_under_a_harness_or_ci_marker() {
        let mut env = crate::sync_context::SyncEnv::new();
        env.insert("CI".into(), "1".into());
        assert!(!phrase_surface_available(&env));
    }

    #[test]
    fn a_refusing_floor_never_shows_a_word() {
        let floor = ServiceFloor::Off;
        let gate = PhraseGate {
            enabled: true,
            service_floor: floor,
        };
        assert_eq!(
            phrase_creation_refusal(Some(&gate), floor),
            Some(PhraseGateRefusal::ServiceFloorOff)
        );
    }
}
