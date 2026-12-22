//! Gateway delivery types: provenance, envelopes, rows and store requests.
//!
//! Upstream counterpart: `thread/gateway/types.ts`. New deliveries always carry provenance; a JSON
//! envelope written before provenance was recorded stays readable and is never attributed to the
//! receiver.

use serde::{Deserialize, Serialize};
use serde_json::Value;

use super::errors::ThreadToolFailure;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayDeliveryMode {
    Auto,
    Steer,
    FollowUp,
}

impl GatewayDeliveryMode {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Steer => "steer",
            Self::FollowUp => "follow_up",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "auto" => Some(Self::Auto),
            "steer" => Some(Self::Steer),
            "follow_up" => Some(Self::FollowUp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DeliveryState {
    Queued,
    Admitting,
    Admitted,
    Applied,
    Refused,
    Uncertain,
}

impl DeliveryState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Queued => "queued",
            Self::Admitting => "admitting",
            Self::Admitted => "admitted",
            Self::Applied => "applied",
            Self::Refused => "refused",
            Self::Uncertain => "uncertain",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "queued" => Some(Self::Queued),
            "admitting" => Some(Self::Admitting),
            "admitted" => Some(Self::Admitted),
            "applied" => Some(Self::Applied),
            "refused" => Some(Self::Refused),
            "uncertain" => Some(Self::Uncertain),
            _ => None,
        }
    }

    pub fn is_open(self) -> bool {
        matches!(self, Self::Queued | Self::Admitting | Self::Admitted)
    }
}

/// The lane a delivery took at its receiver: `start` began a turn on an idle session (through the engine's followUp
/// lane), `steer` joined the running turn, `follow_up` waits behind a turn or a hold (omo#14333).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EffectiveLane {
    Start,
    Steer,
    FollowUp,
}

impl EffectiveLane {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Start => "start",
            Self::Steer => "steer",
            Self::FollowUp => "follow_up",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "start" => Some(Self::Start),
            "steer" => Some(Self::Steer),
            "follow_up" => Some(Self::FollowUp),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RefusalReason {
    NotSteerable,
    TurnConflict,
    Expired,
    /// The sending device lost its admission before the row it sent was taken in (omo#13037 design 5.6).
    SenderNotAdmitted,
    /// The target was closed after the row was taken in, before it read the message (omo#14273, #14313).
    TargetClosed,
    /// A newer delivery from the same sender under the same collapse key replaced it before the target took it
    /// (omo#14428).
    Superseded,
    /// The follow-up's own sender withdrew it by its promised turn id before it started (FAP, #15871).
    Retracted,
}

impl RefusalReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NotSteerable => "not_steerable",
            Self::TurnConflict => "turn_conflict",
            Self::Expired => "expired",
            Self::SenderNotAdmitted => "sender_not_admitted",
            Self::TargetClosed => "target_closed",
            Self::Superseded => "superseded",
            Self::Retracted => "retracted",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "not_steerable" => Some(Self::NotSteerable),
            "turn_conflict" => Some(Self::TurnConflict),
            "expired" => Some(Self::Expired),
            "sender_not_admitted" => Some(Self::SenderNotAdmitted),
            "target_closed" => Some(Self::TargetClosed),
            "superseded" => Some(Self::Superseded),
            "retracted" => Some(Self::Retracted),
            _ => None,
        }
    }
}

/// The refusals a retained delivery receipt reports as application evidence (omo#14623), apart from the historical
/// admission lane the receipt keeps.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReceiptRefusalReason {
    Expired,
    NotSteerable,
    TurnConflict,
    TargetClosed,
}

impl ReceiptRefusalReason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Expired => "expired",
            Self::NotSteerable => "not_steerable",
            Self::TurnConflict => "turn_conflict",
            Self::TargetClosed => "target_closed",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "expired" => Some(Self::Expired),
            "not_steerable" => Some(Self::NotSteerable),
            "turn_conflict" => Some(Self::TurnConflict),
            "target_closed" => Some(Self::TargetClosed),
            _ => None,
        }
    }
}

/// What became of a delivery, read without waking anything: the answer to a sender's receipt query.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReceiptOutcome {
    Pending,
    Admitted,
    Applied,
    OutcomeUnavailable,
    Refused { reason: ReceiptRefusalReason },
}

/// A refused delivery taken in from another device, whose sender is told once (omo#14623).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RefusalNotice {
    pub row_id: String,
    pub delivery_id: String,
    pub device: String,
    pub session: String,
    pub target_durable_id: String,
    pub reason: ReceiptRefusalReason,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProcessIdentity {
    pub pid: i64,
    pub process_start_time: Option<String>,
    pub instance_id: String,
    /// The host generation the claiming runtime runs in; null in a terminal.
    pub runtime_instance: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExternalOrigin {
    pub platform: String,
    pub account_id: String,
    pub chat_id: String,
    pub thread_id: String,
    pub message_id: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EnvelopeOrigin {
    Session { session: String },
    External { external: ExternalOrigin },
}

impl EnvelopeOrigin {
    pub fn session_id(&self) -> Option<&str> {
        match self {
            Self::Session { session } => Some(session),
            Self::External { .. } => None,
        }
    }

    pub fn external(&self) -> Option<&ExternalOrigin> {
        match self {
            Self::Session { .. } => None,
            Self::External { external } => Some(external),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Provenance {
    pub workspace: String,
    pub project: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lane: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryEnvelope {
    pub provenance: Provenance,
    pub origin: EnvelopeOrigin,
    pub actor: String,
    pub via: Vec<String>,
    pub root_id: String,
    pub hop: i64,
    pub delivery_id: String,
    /// A sub-session notice (#15221 row 25): the delivery id of the outside send it reports, rendered as `notice=`
    /// in the header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// JSON written before provenance was recorded remains readable, never attributed to the receiver.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StoredDeliveryEnvelope {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub provenance: Option<Provenance>,
    pub origin: EnvelopeOrigin,
    pub actor: String,
    pub via: Vec<String>,
    pub root_id: String,
    pub hop: i64,
    pub delivery_id: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

impl StoredDeliveryEnvelope {
    pub fn from_envelope(envelope: DeliveryEnvelope) -> Self {
        Self {
            provenance: Some(envelope.provenance),
            origin: envelope.origin,
            actor: envelope.actor,
            via: envelope.via,
            root_id: envelope.root_id,
            hop: envelope.hop,
            delivery_id: envelope.delivery_id,
            notice: envelope.notice,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryRow {
    pub delivery_id: String,
    pub target_durable_id: String,
    pub seq: i64,
    pub sender: String,
    pub sender_turn: Option<String>,
    pub envelope: StoredDeliveryEnvelope,
    pub body: String,
    pub bytes: i64,
    pub mode_requested: GatewayDeliveryMode,
    pub mode_effective: Option<EffectiveLane>,
    pub expected_turn_id: Option<i64>,
    pub state: DeliveryState,
    pub reason: Option<String>,
    pub admitted_by: Option<ProcessIdentity>,
    pub claimed_at: Option<i64>,
    pub attempt: i64,
    pub admission_kind: Option<String>,
    /// What the receiver was parked on when its drain queued the delivery (`approval`); null when it was not (v11,
    /// omo#13014).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub wait_kind: Option<String>,
    pub turn_epoch: Option<i64>,
    pub root_id: String,
    pub hop: i64,
    pub created_at: i64,
    pub updated_at: i64,
    pub expires_at: i64,
    /// The engine's ledger key of a delivery taken in from another device (v12, omo#13037); null on every other row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ledger_id: Option<String>,
    /// The sender's rendered text and display text of such a delivery, handed to the engine unrendered.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbatim_text: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub verbatim_display_text: Option<String>,
    /// The sender's collapse key (v16, omo#14428); null on a row sent without one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_key: Option<String>,
    /// The turn id a follow-up was promised at enqueue (#15871, FAP); null on every other row.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reserved_turn_epoch: Option<i64>,
}

/// Who is sending. Every kind maps to one receipt/budget principal and one causal-graph node.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GatewaySender {
    Session {
        durable_id: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        name: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        cause_delivery_id: Option<String>,
    },
    Cli {
        uid: i64,
        user: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReceiptRef {
    pub idempotency_key: String,
    pub args_hash: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayEndpointKind {
    RpcHost,
    Tui,
}

impl GatewayEndpointKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::RpcHost => "rpc_host",
            Self::Tui => "tui",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EnqueueRequest {
    pub provenance: Provenance,
    pub now: i64,
    pub delivery_id: String,
    pub target_durable_id: String,
    pub sender_principal: String,
    /// The pair rate bucket's sender key; `sender_principal` when absent.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub rate_principal: Option<String>,
    pub sender_node: String,
    pub sender_turn: Option<String>,
    pub cause_delivery_id: Option<String>,
    pub claimed_root_id: Option<String>,
    pub origin: EnvelopeOrigin,
    pub actor: String,
    pub body: String,
    pub mode: GatewayDeliveryMode,
    pub expected_turn_id: Option<i64>,
    pub receipt: ReceiptRef,
    pub endpoint_kind: Option<GatewayEndpointKind>,
    /// Replaces the sender's earlier undelivered delivery to this target under the same key (omo#14428).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub collapse_key: Option<String>,
    /// A sub-session notice (#15221 row 25): the outside send's delivery id, written into the envelope header.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct StoreRefusal {
    pub code: super::errors::ThreadErrorCode,
    pub message: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub details: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum EnqueueOutcome {
    Inserted {
        row: Box<DeliveryRow>,
        queue_position: i64,
    },
    /// The sender's earlier delivery under the same collapse key, already in the session's runtime, absorbed this one
    /// (omo#14428).
    Collapsed {
        row: Box<DeliveryRow>,
        queue_position: i64,
    },
    Replay {
        result: Value,
    },
    Refused {
        code: super::errors::ThreadErrorCode,
        message: String,
        details: Option<Value>,
    },
    Busy,
}

impl EnqueueOutcome {
    pub fn refused(code: &str, message: impl Into<String>) -> Self {
        Self::Refused {
            code: super::errors::ThreadErrorCode::parse(code)
                .unwrap_or_else(|| panic!("unknown thread error code: {code}")),
            message: message.into(),
            details: None,
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct AdmissionLedger {
    pub pending: Vec<String>,
    pub emitted: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileRequest {
    pub now: i64,
    pub target_durable_id: String,
    pub self_identity: ProcessIdentity,
    pub ledger: AdmissionLedger,
    pub session_path: Option<String>,
    /// The session's current turn id, recorded as issued so no reservation names it (#15871).
    pub turn_epoch: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryTransition {
    pub delivery_id: String,
    pub from: DeliveryState,
    pub to: DeliveryState,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReconcileOutcome {
    pub queued: Vec<DeliveryRow>,
    pub transitions: Vec<DeliveryTransition>,
    pub dual_runtime: Vec<String>,
    // The reconcile floor (issued ids, reserved-through) has no consumer in this fork: the engine
    // (`maho-core` external admission) takes no `reserveTurnsThrough` seat, so a promised id another run took is
    // re-promised by the drain's rereserve instead (#15871).
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ClaimRequest {
    pub now: i64,
    pub delivery_id: String,
    /// A registered drain must still own this endpoint when the store takes the claim.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub incarnation: Option<String>,
    pub self_identity: ProcessIdentity,
    pub lane: EffectiveLane,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ClaimOutcome {
    Claimed {
        row: Box<DeliveryRow>,
    },
    Lost {
        state: Option<DeliveryState>,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<ClaimLostReason>,
    },
}

/// Why a claim on a still-queued row was lost: a carrier is opening the session under a live lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ClaimLostReason {
    Opening,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum OutcomeRecord {
    Admitted {
        admission_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_kind: Option<String>,
        turn_epoch: i64,
        /// The lane the admission actually took, when it differs from the one claimed (decided again at admission).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_effective: Option<EffectiveLane>,
    },
    Applied {
        admission_kind: String,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        wait_kind: Option<String>,
        turn_epoch: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        mode_effective: Option<EffectiveLane>,
    },
    Requeue,
    Refused {
        reason: RefusalReason,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct RecordOutcomeRequest {
    pub now: i64,
    pub delivery_id: String,
    pub self_identity: ProcessIdentity,
    pub outcome: OutcomeRecord,
}

/// What the receiver is parked on while a delivery waits (omo#13037 5.1): an approval (a tool permission or question) a
/// human must answer on that device, a hold on the session, or the wake of a session no engine runs. `device` is the
/// account device it waits on; absent when this install has no device identity (#13014).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeliveryWait {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub device: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind")]
pub enum GatewayDeliveryDelivery {
    // FAP names (#16509) serialize; the pre-rename names still read, so a receipt an older binary completed
    // replays instead of failing this build's typed read (`engine.rs` Replay).
    #[serde(rename = "new_turn", alias = "started")]
    NewTurn { turn_id: String },
    #[serde(rename = "steer", alias = "steered")]
    Steer { turn_id: String },
    #[serde(rename = "follow_up", alias = "queued")]
    FollowUp {
        queue_position: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        waiting_on: Option<DeliveryWait>,
        /// A follow-up's own turn id, promised at enqueue (#15871).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
    #[serde(rename = "queued_offline")]
    QueuedOffline {
        queue_position: i64,
        #[serde(default, skip_serializing_if = "Option::is_none")]
        reason: Option<String>,
        /// A follow-up's own turn id, promised at enqueue (#15871).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        turn_id: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayDeliverySuccess {
    pub thread_id: String,
    pub delivery_id: String,
    pub message_seq: i64,
    pub delivery: GatewayDeliveryDelivery,
    pub effective_mode: String,
    pub endpoint_kind: Option<GatewayEndpointKind>,
    pub deduplicated: bool,
    /// A collapse-key repeat the target already held an earlier message for: this send's text was not delivered
    /// (omo#14428, #14431).
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub collapsed: bool,
    /// What became of the delivery, answered on a retry of an earlier send (omo#14623).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub outcome: Option<ReceiptOutcome>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GatewayDeliveryResult {
    Ok {
        thread_id: String,
        delivery_id: String,
        message_seq: i64,
        delivery: GatewayDeliveryDelivery,
        effective_mode: String,
        endpoint_kind: Option<GatewayEndpointKind>,
        deduplicated: bool,
        /// A collapse-key repeat the target already held an earlier message for: this send's text was not delivered
        /// (omo#14428, #14431).
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        collapsed: bool,
        /// What became of the delivery, answered on a retry of an earlier send (omo#14623).
        #[serde(default, skip_serializing_if = "Option::is_none")]
        outcome: Option<ReceiptOutcome>,
    },
    Error {
        error: ThreadToolFailure,
    },
}

/// A delivery record another device's service attested, as the sender's relay leg writes it (`remote/relay-transport.ts`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeSender {
    pub kind: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeRecord {
    pub session_id: String,
    pub delivery_id: String,
    pub text: String,
    pub display_text: String,
    pub sender: IntakeSender,
    pub deliver_as: String,
    pub chain_count: i64,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum IntakeOutcome {
    Queued {
        delivery_id: String,
        row_id: String,
        ledger_id: String,
        queue_position: i64,
        deduplicated: bool,
    },
    Busy,
    Refused {
        code: super::errors::ThreadErrorCode,
        message: String,
        details: Option<Value>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct IntakeRequest {
    pub now: i64,
    pub attested_device: String,
    pub record: IntakeRecord,
    pub provenance: Provenance,
    pub target_session_kind: String,
    pub chain_count_limit: Option<i64>,
    /// A sub-session notice the sender's relay frame carried (#15221 row 25): the outside send's delivery id, kept on
    /// the row's envelope so the receiving drain passes the notice on to the target's openers.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub notice: Option<String>,
}

/// A legacy mailbox item that can never be delivered; it is reported, not imported.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LegacyMailboxSkip {
    pub message_seq: i64,
    pub target: String,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum GatewayStoreEvent {
    ExtensionError {
        extension: String,
        phase: String,
        error: String,
    },
    Busy {
        op: String,
    },
    LockWaitExceeded {
        op: String,
        waited_ms: i64,
    },
    CompletionsEmitted {
        session_durable_id: String,
        cursors: Vec<i64>,
    },
    Paused {
        hook: String,
    },
    Barrier {
        op: String,
    },
    LegacyMailboxInvalid {
        directory: String,
        error: String,
    },
    LegacyMailboxSkipped {
        directory: String,
        items: Vec<LegacyMailboxSkip>,
    },
    StoreClosed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum GatewayTestHookAction {
    Pause,
    Sigkill,
    Throw,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStoreTestHooks {
    pub before_db_commit: Option<GatewayTestHookAction>,
    pub after_db_commit: Option<GatewayTestHookAction>,
    pub announce_barrier: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStoreConfig {
    pub agent_dir: String,
    pub busy_timeout_ms: u64,
    pub lock_wait_max_ms: u64,
    pub instance_id: String,
    pub runtime_instance: Option<String>,
    pub legacy_mailbox_directories: Vec<String>,
    pub test_hooks: GatewayStoreTestHooks,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct GatewayStoreStats {
    pub writes: i64,
    pub marker_unlinks: i64,
    pub transactions: i64,
}

#[cfg(test)]
mod delivery_kind_serde_tests {
    use serde_json::Value;

    use super::{GatewayDeliveryDelivery, GatewayDeliveryResult};
    use serde_json::json;

    #[test]
    fn delivery_kinds_serialize_in_fap_names() {
        let cases = [
            (
                GatewayDeliveryDelivery::NewTurn {
                    turn_id: "3".into(),
                },
                "new_turn",
            ),
            (
                GatewayDeliveryDelivery::Steer {
                    turn_id: "3".into(),
                },
                "steer",
            ),
            (
                GatewayDeliveryDelivery::FollowUp {
                    queue_position: 2,
                    waiting_on: None,
                    turn_id: Some("4".into()),
                },
                "follow_up",
            ),
            (
                GatewayDeliveryDelivery::QueuedOffline {
                    queue_position: 1,
                    reason: None,
                    turn_id: None,
                },
                "queued_offline",
            ),
        ];
        for (delivery, kind) in cases {
            let value = serde_json::to_value(&delivery).expect("serialize");
            assert_eq!(value["kind"], json!(kind), "kind for {delivery:?}");
            assert_ne!(value["kind"], json!("QueuedOffline"));
            let back: GatewayDeliveryDelivery =
                serde_json::from_value(value.clone()).expect("deserialize");
            assert_eq!(back, delivery);
        }
        // A peer's queued_offline receipt still parses.
        let peer: GatewayDeliveryDelivery = serde_json::from_value(json!({
            "kind": "queued_offline", "queue_position": 1
        }))
        .expect("peer queued_offline parses");
        assert!(matches!(
            peer,
            GatewayDeliveryDelivery::QueuedOffline { .. }
        ));
    }

    #[test]
    fn a_receipt_completed_before_the_fap_rename_still_reads_and_serializes_in_fap_names() {
        // A stored receipt from a build that named the kinds started/steered/queued (and a mixed-version peer's
        // answer in those names) reads back into the same variants; writing it again uses the FAP names.
        let cases: Vec<(Value, GatewayDeliveryDelivery, &str)> = vec![
            (
                json!({ "kind": "started", "turn_id": "7" }),
                GatewayDeliveryDelivery::NewTurn {
                    turn_id: "7".into(),
                },
                "new_turn",
            ),
            (
                json!({ "kind": "steered", "turn_id": "7" }),
                GatewayDeliveryDelivery::Steer {
                    turn_id: "7".into(),
                },
                "steer",
            ),
            (
                json!({ "kind": "queued", "queue_position": 2 }),
                GatewayDeliveryDelivery::FollowUp {
                    queue_position: 2,
                    waiting_on: None,
                    turn_id: None,
                },
                "follow_up",
            ),
        ];
        for (stored, expected, fap_name) in cases {
            let read: GatewayDeliveryDelivery =
                serde_json::from_value(stored).expect("pre-rename receipt reads");
            assert_eq!(read, expected);
            let written = serde_json::to_value(&read).expect("serialize");
            assert_eq!(written["kind"], json!(fap_name));
        }
        // The whole stored result replays through the typed read the engine's Replay path uses.
        let replay: GatewayDeliveryResult = serde_json::from_value(json!({
            "kind": "ok",
            "thread_id": "dur-1",
            "delivery_id": "d-1",
            "message_seq": 3,
            "delivery": { "kind": "steered", "turn_id": "9" },
            "effective_mode": "steer",
            "endpoint_kind": null,
            "deduplicated": false,
        }))
        .expect("pre-rename stored result reads");
        assert!(matches!(
            replay,
            GatewayDeliveryResult::Ok {
                delivery: GatewayDeliveryDelivery::Steer { .. },
                ..
            }
        ));
    }
}
