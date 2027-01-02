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

use std::io::{BufRead, Write};

use memory_core::sync::{
    account::{
        enable::{EnableOutcome, enable_sync},
        http::{PhraseKeyBlocker, PhraseKeyBlockerReason},
    },
    crypto::{
        parse::{Principal, RecoveryKey, Survivable},
        signatures::canonical,
    },
    genesis::{
        build::build_genesis,
        intent_store::{
            genesis_intent_location, load_genesis_intent, phrase_marker_place,
            retire_genesis_intent, store_genesis_intent,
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
    /// The service refused the first device's genesis append; a rate limit keeps the stored
    /// genesis for the next run, any other refusal drops it (the phrase was never saved).
    GenesisRefused(memory_core::sync::recovery::ports::TransportRefusal),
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
                | Self::GenesisRefused(_)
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

/// One enable run's answer, and whether a phrase an earlier run showed on this device turned out
/// never saved (the person is told to discard it before anything else happens).
#[derive(Debug, PartialEq, Eq)]
pub struct EnableRun {
    pub outcome: EnableVerbOutcome,
    pub earlier_phrase_void: bool,
}

/// Turns sync on through [`enable_sync`], then creates the first device's phrase genesis when the
/// account has none yet. The whole run holds this device's genesis ceremony lock, so a second
/// `mhc sync enable` answers in progress instead of minting a second phrase; a genesis an earlier
/// run stored but did not finish is completed first (upstream enable.ts, complete.ts).
pub async fn run_enable(input: EnableInput<'_>) -> Result<EnableRun, String> {
    let context = input.context;
    let location = intent_location(context);
    let Some(_lock) = CeremonyLock::acquire(&location)? else {
        return Ok(EnableRun {
            outcome: EnableVerbOutcome::InProgress,
            earlier_phrase_void: false,
        });
    };
    let chain = context.account_http();
    let pairing =
        memory_core::sync::account::pairing_http::create_pairing_http(context.account_http());
    // Every switch call and pin write below runs under the sign-in this verb started with.
    context.hold_sign_in().await?;
    if let Some(intent) = load_genesis_intent(&location).map_err(|error| error.to_string())? {
        let digest = intent["genesisDigest"]
            .as_str()
            .ok_or("mhc sync enable: the stored genesis is unreadable")?
            .to_owned();
        pairing
            .set_account_sync(true)
            .await
            .map_err(|error| format!("mhc sync enable: {error}"))?;
        memory_core::sync::account::device_switch::turn_device_sync_on(
            &pairing,
            &context.service_device_id,
            &context.pin_dir,
            &context.account,
        )
        .await
        .map_err(|error| format!("mhc sync enable: {error}"))?;
        let outcome = complete_genesis(
            context,
            &chain,
            &pairing,
            &location,
            &digest,
            &intent["request"],
        )
        .await?;
        return Ok(EnableRun {
            outcome,
            earlier_phrase_void: false,
        });
    }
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
        EnableOutcome::Joined => Ok(EnableRun {
            outcome: EnableVerbOutcome::Joined { created: false },
            earlier_phrase_void: false,
        }),
        EnableOutcome::JoinRequired => Ok(EnableRun {
            outcome: EnableVerbOutcome::JoinRequired,
            earlier_phrase_void: false,
        }),
        EnableOutcome::NeedsFirstDevice => first_device(input, &chain, &pairing).await,
    }
}

fn intent_location(context: &SyncContext) -> std::path::PathBuf {
    genesis_intent_location(
        &context.pin_dir,
        &context.account,
        &context.keyring.principal().id,
    )
}

/// This device's genesis ceremony lock: the file `genesis_lock_held_by_live_owner` reads, held for
/// one enable run and released on drop.
struct CeremonyLock {
    path: std::path::PathBuf,
    nonce: String,
}

impl CeremonyLock {
    /// The lock, or `None` when another live process holds it.
    fn acquire(location: &std::path::Path) -> Result<Option<Self>, String> {
        use memory_core::locks::acquire::{AcquireLockError, AcquireLockOptions, acquire_lock};
        use memory_core::locks::lock_record::{CreateLockRecordOptions, create_lock_record};
        let path = std::path::PathBuf::from(format!("{}.lock", location.to_string_lossy()));
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent).map_err(|error| format!("mhc sync enable: {error}"))?;
        }
        let record = create_lock_record("sync-genesis", CreateLockRecordOptions::default())
            .map_err(|error| format!("mhc sync enable: {error:?}"))?;
        match acquire_lock(&path, &record, &AcquireLockOptions::default()) {
            Ok(()) => Ok(Some(Self {
                path,
                nonce: record.nonce,
            })),
            Err(AcquireLockError::Contention(_)) => Ok(None),
            Err(error) => Err(format!("mhc sync enable: {error}")),
        }
    }
}

impl Drop for CeremonyLock {
    fn drop(&mut self) {
        // A lock left behind by a failed release is a dead owner's, which the next run takes over.
        let _ = memory_core::locks::acquire::release_lock(&self.path, self.nonce.as_str());
    }
}

/// Completes a stored genesis transaction, and only that one (upstream complete.ts): appends it
/// unless the served chain already starts with it, walks the chain from this device's creator
/// anchor, pins the root and retires the intent. A service refusal retires the intent and the
/// marker so the next run starts over; a lost race joins the winner's chain.
async fn complete_genesis(
    context: &SyncContext,
    chain: &memory_core::sync::account::http::AccountHttp,
    pairing: &memory_core::sync::account::pairing_http::PairingHttp,
    location: &std::path::Path,
    digest: &str,
    request: &serde_json::Value,
) -> Result<EnableVerbOutcome, String> {
    use memory_core::sync::recovery::ports::TransportRefusal;
    let failed = |error: &dyn std::fmt::Display| format!("mhc sync enable: {error}");
    let first_digest = |keys: &[serde_json::Value]| {
        keys.first()
            .and_then(|key| key["digest"].as_str())
            .map(str::to_owned)
    };
    let keys = chain
        .list_keys()
        .await
        .map_err(|error| failed(&error))?
        .ok_or("mhc sync enable: the service returned a malformed key list")?;
    if first_digest(&keys).as_deref() != Some(digest) {
        match chain
            .append_genesis(request)
            .await
            .map_err(|error| failed(&error))?
        {
            Ok(1) => {}
            Ok(_) => {
                return Err("mhc sync enable: the service placed the genesis off the root".into());
            }
            Err(TransportRefusal::StaleBase) => {
                let current = chain
                    .list_keys()
                    .await
                    .map_err(|error| failed(&error))?
                    .ok_or("mhc sync enable: the service returned a malformed key list")?;
                if first_digest(&current).as_deref() != Some(digest) {
                    // Another device's genesis won: this phrase was never saved, and this device
                    // joins that chain instead.
                    forget_ceremony(context, location)?;
                    return Ok(EnableVerbOutcome::JoinRequired);
                }
            }
            Err(TransportRefusal::RateLimited) => {
                // The intent stays; the next run resumes this exact transaction.
                return Ok(EnableVerbOutcome::GenesisRefused(
                    TransportRefusal::RateLimited,
                ));
            }
            Err(refusal) => {
                // The words shown were never saved: withdraw this device's switch and start over
                // next time. The account switch is shared consent and stays (upstream review LOW).
                forget_ceremony(context, location)?;
                pairing
                    .set_device_sync(&context.service_device_id, false)
                    .await
                    .map_err(|error| failed(&error))?;
                return Ok(EnableVerbOutcome::GenesisRefused(refusal));
            }
        }
    }
    let mut walked = memory_core::sync::account::account_chain::open_account_chain(
        context.account.clone(),
        memory_core::sync::crypto::anchor::ChainAnchor::Bootstrap(
            memory_core::sync::crypto::anchor::creator_anchor(
                context.account.clone(),
                context.keyring.as_ref(),
            ),
        ),
        context.keyring.clone(),
        chain.clone(),
        memory_core::sync::crypto::rejection::RejectionCounter::default(),
    )
    .await
    .map_err(|error| failed(&error))?;
    let served = chain
        .state()
        .await
        .map_err(|error| failed(&error))?
        .ok_or("mhc sync enable: the service returned a malformed state")?;
    walked
        .reach(served.head.seq)
        .await
        .map_err(|error| failed(&error))?;
    let Some(pin) = walked
        .state()
        .pin()
        .cloned()
        .filter(|pin| walked.state().anchored() && pin.genesis_digest() == digest)
    else {
        return Err(
            "mhc sync enable: the served chain does not start from this device's genesis".into(),
        );
    };
    if !walked.is_member() {
        return Err("mhc sync enable: the genesis does not admit this device".into());
    }
    context.hold_sign_in().await?;
    memory_core::sync::crypto::trust_pin::pin_trust_anchor(
        &context.pin_dir,
        &context.account,
        &pin,
    )
    .map_err(|error| failed(&error))?;
    retire_genesis_intent(location).map_err(|error| failed(&error))?;
    delete_phrase_genesis_marker(&place_of(context)).map_err(|error| failed(&error))?;
    Ok(EnableVerbOutcome::Joined { created: true })
}

/// Drops a ceremony whose words were never saved: its intent and its marker.
fn forget_ceremony(context: &SyncContext, location: &std::path::Path) -> Result<(), String> {
    retire_genesis_intent(location).map_err(|error| format!("mhc sync enable: {error}"))?;
    delete_phrase_genesis_marker(&place_of(context))
        .map_err(|error| format!("mhc sync enable: {error}"))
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
) -> Result<EnableRun, String> {
    let context = input.context;
    let place = place_of(context);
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
    let earlier = genesis_phrase_state(
        &place,
        &GenesisPhraseFacts {
            // The caller completed any stored intent before reaching here.
            intent_present: false,
            pinned_genesis_digest: pinned.as_deref(),
            chain_empty,
        },
    )
    .map_err(|error| format!("mhc sync enable: {error}"))?;
    let earlier_phrase_void = match earlier {
        GenesisPhraseState::Saved => false,
        // A phrase an earlier run showed was certainly not saved: the person is told to discard
        // it, and this run goes on (upstream's void notice, then the rerun).
        GenesisPhraseState::Void => true,
        GenesisPhraseState::Unresolved => {
            return Ok(EnableRun {
                outcome: EnableVerbOutcome::AcknowledgeRequired,
                earlier_phrase_void: false,
            });
        }
        GenesisPhraseState::None => false,
    };
    if earlier_phrase_void || matches!(earlier, GenesisPhraseState::Saved) {
        delete_phrase_genesis_marker(&place)
            .map_err(|error| format!("mhc sync enable: {error}"))?;
    }
    let run = |outcome| EnableRun {
        outcome,
        earlier_phrase_void,
    };
    if !chain_empty {
        // The account already has a chain: this device joins it, and no phrase is ever shown.
        return Ok(run(EnableVerbOutcome::JoinRequired));
    }
    let Some(surface) = input.surface else {
        return Ok(run(EnableVerbOutcome::PhraseUnavailable {
            reason: PhraseGateRefusal::Disabled,
            devices: Vec::new(),
        }));
    };
    let Some(method) = input.method else {
        return Ok(run(EnableVerbOutcome::MethodRequired {
            methods: vec![EnableMethod::Phrase],
        }));
    };
    Ok(run(match method {
        EnableMethod::Passkey => EnableVerbOutcome::PasskeyUnavailable,
        EnableMethod::Phrase => create_phrase_genesis(context, chain, pairing, surface).await?,
    }))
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
                base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(nonce)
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
    let request = serde_json::to_value(&append).map_err(|error| error.to_string())?;
    let intent = serde_json::json!({
        "version": 1,
        "account": context.account,
        "serviceOrigin": context.service_origin,
        "serviceDeviceId": context.service_device_id,
        "syncPrincipal": context.keyring.principal().id,
        "genesisDigest": digest,
        "request": request,
    });
    context.hold_sign_in().await?;
    store_genesis_intent(&location, &intent)
        .map_err(|error| format!("mhc sync enable: {error}"))?;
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
    // From here a failure keeps the intent, and the next run completes this exact transaction.
    complete_genesis(context, chain, pairing, &location, &digest, &request).await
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
        use aws_lc_rs::signature::Ed25519KeyPair;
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

/// Whether a recovery phrase may be shown on this process's terminal: the one terminal check
/// (security design 5.2, #15556) admits it - the caller in the foreground of its own controlling
/// terminal with both stdio on it, no agent marker or harness on the walk, and every holder a
/// listed terminal host. Default deny: anything else never sees a word.
pub fn phrase_terminal_admitted(ports: &dyn crate::terminal_check::TerminalPorts) -> bool {
    crate::terminal_check::classify_terminal(ports, &crate::terminal_check::terminal_hosts())
        .is_ok()
}

/// The person runs the verb from a terminal; an agent harness or a redirect never sees words.
pub const RUN_IT_YOURSELF: &str = "Run `mhc sync enable` yourself in a terminal.";
const DESKTOP_SETUP: &str =
    "To set up your first device, use the OmO desktop app on a device that supports passkey setup.";
const CANCELLED: &str = "Turning on memory sync was cancelled. Nothing was saved.";
const EARLIER_PHRASE_VOID: &str = "The recovery phrase an earlier `mhc sync enable` showed on this device was never saved. Discard it.";
const GENESIS_RATE_LIMITED: &str = "The sync service is limiting requests right now. Wait a few minutes, then run `mhc sync enable` again to finish turning sync on.";
const GENESIS_REFUSED: &str = "The sync service refused this account's first recovery key, so the recovery phrase shown was not saved. Discard it and run `mhc sync enable` again.";
const CEREMONY_RUNNING: &str = "Another OmO window or terminal on this device is in the middle of a recovery setup. Finish or cancel it there, then run `mhc sync enable` again.";
const JOIN_PENDING: &str = "Approve this device from a device that already syncs, or use the desktop app. Then run `mhc sync status` to check it joined.";
const ENABLE_USAGE: &str = "usage: mhc sync enable\n\n  Turns memory sync on for this device. On your account's first device it creates the\n  account's recovery phrase on this terminal.";

/// The line naming a device the service says must update before a phrase key is accepted (#14433).
pub fn update_device_first(label: &str) -> String {
    format!(
        "{label} is blocking recovery phrase setup. Update OmO there and let it sync, or revoke a stale record in `mhc remote devices`, then run `mhc sync enable` again."
    )
}

fn kind_label(kind: &str) -> &str {
    match kind {
        "desktop" => "desktop app",
        "cli" => "CLI",
        other => other,
    }
}

fn device_tag(blocker: &PhraseKeyBlocker) -> String {
    let kind = kind_label(blocker.kind.trim());
    if kind.is_empty() {
        blocker.label.clone()
    } else {
        format!("{} ({kind})", blocker.label)
    }
}

fn date_part(iso: &str) -> &str {
    let trimmed = iso.trim();
    if let Some(date) = trimmed.get(0..10)
        && date.as_bytes().iter().enumerate().all(|(index, byte)| {
            if matches!(index, 4 | 7) {
                *byte == b'-'
            } else {
                byte.is_ascii_digit()
            }
        })
    {
        date
    } else if trimmed.is_empty() {
        "an unknown date"
    } else {
        trimmed
    }
}

/// Renders a per-device phrase-setup blocker (#16125): names the device kind and exact reason,
/// never claiming "older than 5.1.74" unless the service positively reported `older_client`.
pub fn describe_phrase_blocker(blocker: &PhraseKeyBlocker) -> String {
    let tag = device_tag(blocker);
    let seen = date_part(&blocker.last_sync_at);
    match blocker.reason {
        Some(PhraseKeyBlockerReason::OlderClient) => format!(
            "Update OmO on {tag} first (its last sync request came from an omo older than 5.1.74), then run `mhc sync enable` again."
        ),
        Some(PhraseKeyBlockerReason::NeverSynced) => format!(
            "{tag} has sync on but hasn't synced since {seen}. Open OmO there so it syncs, or remove it in `mhc remote devices`, then run `mhc sync enable` again."
        ),
        Some(PhraseKeyBlockerReason::DuplicateRecord) => format!(
            "{tag} is a second record with this name, last seen {seen}. Revoke the stale record in `mhc remote devices`, then run `mhc sync enable` again."
        ),
        None => format!(
            "{tag} is blocking recovery phrase setup (last seen {seen}). Update OmO there and let it sync, or revoke it in `mhc remote devices`, then run `mhc sync enable` again."
        ),
    }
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
                devices.iter().map(describe_phrase_blocker).collect()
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
        EnableVerbOutcome::GenesisRefused(refusal) => (
            Vec::new(),
            vec![
                if *refusal == memory_core::sync::recovery::ports::TransportRefusal::RateLimited {
                    GENESIS_RATE_LIMITED
                } else {
                    GENESIS_REFUSED
                }
                .to_owned(),
            ],
            crate::exit::RemoteExit::Failed.code(),
        ),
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
/// Answers `--help` and an unknown argument before any sign-in is read; `None` means run.
pub fn enable_args(ctx: &crate::context::RemoteContext, args: &[String]) -> Option<i32> {
    if args.iter().any(|arg| crate::usage::is_help_flag(arg)) {
        ctx.out(ENABLE_USAGE);
        return Some(crate::exit::RemoteExit::Ok.code());
    }
    let other = args.first()?;
    ctx.err(&format!("mhc sync enable: unknown argument {other}"));
    ctx.err(ENABLE_USAGE);
    Some(crate::exit::RemoteExit::Usage.code())
}

/// Runs `mhc sync enable` over a signed-in context, its arguments already checked by
/// [`enable_args`]; the process exit code.
pub async fn run_enable_verb(ctx: &crate::context::RemoteContext, context: &SyncContext) -> i32 {
    let available = phrase_terminal_admitted(crate::terminal_check::real_terminal_ports().as_ref());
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
        Ok(run) => run,
        Err(error) => {
            ctx.err(&error);
            return crate::exit::RemoteExit::Failed.code();
        }
    };
    if outcome.earlier_phrase_void {
        ctx.err(EARLIER_PHRASE_VOID);
    }
    let (lines, errors, code) = enable_report(&outcome.outcome, available);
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

    #[test]
    fn a_second_enable_on_this_device_finds_the_ceremony_held() -> Result<(), String> {
        let dir = tempfile::tempdir().map_err(|error| error.to_string())?;
        let location = dir.path().join("intent");
        let first = CeremonyLock::acquire(&location)?;
        assert!(first.is_some());
        assert!(CeremonyLock::acquire(&location)?.is_none());
        drop(first);
        assert!(CeremonyLock::acquire(&location)?.is_some());
        Ok(())
    }

    #[test]
    fn a_rate_limited_genesis_is_resumed_and_any_other_refusal_starts_over() {
        use memory_core::sync::recovery::ports::TransportRefusal;
        let (_, limited, code) = enable_report(
            &EnableVerbOutcome::GenesisRefused(TransportRefusal::RateLimited),
            true,
        );
        assert_eq!(limited, vec![GENESIS_RATE_LIMITED.to_owned()]);
        assert_eq!(code, crate::exit::RemoteExit::Failed.code());
        let (_, refused, _) = enable_report(
            &EnableVerbOutcome::GenesisRefused(TransportRefusal::Refused),
            true,
        );
        assert_eq!(refused, vec![GENESIS_REFUSED.to_owned()]);
    }

    fn blocker(label: &str) -> PhraseKeyBlocker {
        PhraseKeyBlocker {
            label: label.into(),
            kind: "device".into(),
            platform: "linux".into(),
            last_sync_at: String::new(),
            reason: None,
        }
    }

    fn blocker_with(
        label: &str,
        kind: &str,
        last_sync_at: &str,
        reason: Option<PhraseKeyBlockerReason>,
    ) -> PhraseKeyBlocker {
        PhraseKeyBlocker {
            label: label.into(),
            kind: kind.into(),
            platform: "windows".into(),
            last_sync_at: last_sync_at.into(),
            reason,
        }
    }

    #[test]
    fn phrase_blockers_name_the_device_kind_and_exact_reason() {
        let older = describe_phrase_blocker(&blocker_with(
            "WorkPC",
            "desktop",
            "2026-11-20T12:00:00.000Z",
            Some(PhraseKeyBlockerReason::OlderClient),
        ));
        assert!(older.contains("WorkPC (desktop app)"));
        assert!(older.contains("older than 5.1.74"));

        let never = describe_phrase_blocker(&blocker_with(
            "WorkPC",
            "cli",
            "2026-11-20T12:00:00.000Z",
            Some(PhraseKeyBlockerReason::NeverSynced),
        ));
        assert!(never.contains("WorkPC (CLI)"));
        assert!(never.contains("hasn't synced since 2026-11-20"));
        assert!(never.contains("mhc remote devices"));
        assert!(!never.contains("5.1.74"));

        let duplicate = describe_phrase_blocker(&blocker_with(
            "WorkPC",
            "cli",
            "2026-11-18T00:00:00.000Z",
            Some(PhraseKeyBlockerReason::DuplicateRecord),
        ));
        assert!(duplicate.contains("WorkPC (CLI)"));
        assert!(duplicate.contains("second record with this name"));
        assert!(duplicate.contains("2026-11-18"));
        assert!(duplicate.contains("mhc remote devices"));
        assert!(!duplicate.contains("5.1.74"));

        let legacy = describe_phrase_blocker(&blocker_with(
            "LegacyPC",
            "desktop",
            "2026-11-15T00:00:00.000Z",
            None,
        ));
        assert!(legacy.contains("LegacyPC (desktop app)"));
        assert!(legacy.contains("mhc remote devices"));
        assert!(!legacy.contains("5.1.74"));
        assert!(!update_device_first("LegacyPC").contains("5.1.74"));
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
            vec![
                describe_phrase_blocker(&blocker("laptop")),
                describe_phrase_blocker(&blocker("desk"))
            ]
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
    fn a_platform_the_terminal_check_cannot_read_never_shows_a_phrase() {
        assert!(!phrase_terminal_admitted(
            &crate::terminal_check::UnsupportedPorts::new()
        ));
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
