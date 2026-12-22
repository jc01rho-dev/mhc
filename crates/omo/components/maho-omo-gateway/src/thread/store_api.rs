//! The gateway store facade's API.
//!
//! Upstream counterpart: `thread/gateway/store-api.ts`. Every call is synchronous: the store owns one
//! connection and the worker protocol serializes calls onto it.

use std::collections::BTreeMap;
use std::sync::Arc;

use serde_json::Value;

use super::backlog::TargetBacklog;
use super::store_extensions::{
    DeclaredSessionOp, SessionCaller, StoreExtensionRegistration, StoreExtensionResult,
};
use super::store_ops::{DeliveryView, ReceiptOutcomeRequest, StoreError};
use super::store_tool_receipts::{
    ReconcileRemoteReceiptRequest, RemoteReceipt, ToolReceiptBegin, ToolReceiptBeginRequest,
    ToolReceiptReviseRequest, ToolReceiptScope, ToolReceiptSettleRequest,
};
use super::types::{
    ClaimOutcome, ClaimRequest, DeliveryRow, DeliveryState, EnqueueOutcome, EnqueueRequest,
    GatewayStoreStats, IntakeOutcome, IntakeRequest, ProcessIdentity, ReceiptOutcome,
    ReconcileOutcome, ReconcileRequest, RecordOutcomeRequest, RefusalNotice, RefusalReason,
};

pub type ExtensionErrorListener = Arc<dyn Fn(&str, &str) + Send + Sync>;

pub trait GatewayStoreApi: Send + Sync {
    fn on_after_commit_error(&self, _listener: ExtensionErrorListener) {}
    /// The store's busy timeout: the delay before a caller re-arms an operation that failed with a lock-wait error.
    fn busy_timeout_ms(&self) -> u64;
    /// The clock this store's rows are stamped and expired against.
    fn now(&self) -> i64;
    fn identity(&self) -> Result<ProcessIdentity, StoreError>;
    fn enqueue(&self, request: &EnqueueRequest) -> Result<EnqueueOutcome, StoreError>;
    /// Takes in a record another device's service attested (#13037 design 5.5).
    fn intake(&self, request: &IntakeRequest) -> Result<IntakeOutcome, StoreError>;
    fn reconcile(&self, request: &ReconcileRequest) -> Result<ReconcileOutcome, StoreError>;
    fn claim(&self, request: &ClaimRequest) -> Result<ClaimOutcome, StoreError>;
    fn record_outcome(&self, request: &RecordOutcomeRequest) -> Result<ClaimOutcome, StoreError>;
    fn refuse_queued(
        &self,
        now: i64,
        delivery_id: &str,
        reason: RefusalReason,
    ) -> Result<bool, StoreError>;
    /// The engine refused a follow-up's promised id because a run already took it: the follow-up is promised the
    /// next free id, in one transaction (#15871).
    fn rereserve_turn(
        &self,
        delivery_id: &str,
        target_durable_id: &str,
        issued: i64,
    ) -> Result<i64, StoreError>;
    /// A live receiver holds a follow-up in order behind its running turn or the question it waits on: the row
    /// does not expire while it is held (#15871).
    fn hold_queued(
        &self,
        now: i64,
        delivery_id: &str,
        wait_kind: Option<&str>,
    ) -> Result<bool, StoreError>;
    /// A delivery its session took in and handed back unread at a graceful close (omo#14313); never an applied row.
    fn refuse_returned(
        &self,
        now: i64,
        delivery_id: &str,
        reason: RefusalReason,
    ) -> Result<bool, StoreError>;
    fn complete_receipt(
        &self,
        now: i64,
        principal: &str,
        idempotency_key: &str,
        result: &Value,
    ) -> Result<bool, StoreError>;
    fn abandon_receipt(
        &self,
        now: i64,
        principal: &str,
        idempotency_key: &str,
        error_note: &str,
    ) -> Result<bool, StoreError>;
    fn delivery_view(&self, delivery_id: &str) -> Result<Option<DeliveryView>, StoreError>;
    /// A query-only read of one delivery's outcome (omo#14623): no receipt, admission, marker or wake is written.
    fn receipt_outcome(
        &self,
        request: &ReceiptOutcomeRequest,
    ) -> Result<ReceiptOutcome, StoreError>;
    /// Bounded refusal-only candidates for the notices a consumer sends back to the original sender's device.
    fn refusal_notices(&self, now: i64) -> Result<Vec<RefusalNotice>, StoreError>;
    /// Claims one notice for its single send, rate limited per original peer unless `suppress` only records it.
    fn claim_refusal_notice(
        &self,
        now: i64,
        notice: &RefusalNotice,
        suppress: bool,
    ) -> Result<bool, StoreError>;
    fn remote_receipt(
        &self,
        now: i64,
        principal: &str,
        delivery_id: &str,
    ) -> Result<Option<RemoteReceipt>, StoreError>;
    fn reconcile_remote_receipt(
        &self,
        request: &ReconcileRemoteReceiptRequest,
    ) -> Result<ReceiptOutcome, StoreError>;
    fn tool_receipt_begin(
        &self,
        request: &ToolReceiptBeginRequest,
    ) -> Result<ToolReceiptBegin, StoreError>;
    fn tool_receipt_settle(&self, request: &ToolReceiptSettleRequest) -> Result<bool, StoreError>;
    fn tool_receipt_revise(&self, request: &ToolReceiptReviseRequest) -> Result<bool, StoreError>;
    /// Drops this instance's `prepared` receipt for a call that wrote nothing, so the same key runs again.
    fn tool_receipt_release(&self, scope: &ToolReceiptScope) -> Result<bool, StoreError>;
    fn list(
        &self,
        target_durable_id: Option<&str>,
        root_id: Option<&str>,
        states: Option<&[DeliveryState]>,
    ) -> Result<Vec<DeliveryRow>, StoreError>;
    fn is_referenced(&self, durable_id: &str) -> Result<bool, StoreError>;
    /// Each session's undelivered deliveries (omo#14428), keyed by durable id; a session holding none is absent.
    fn backlogs(
        &self,
        durable_ids: &[String],
    ) -> Result<BTreeMap<String, TargetBacklog>, StoreError>;
    fn journal_mode(&self) -> Result<String, StoreError>;
    fn stats(&self) -> GatewayStoreStats;

    fn register_incarnation(
        &self,
        durable_id: &str,
        incarnation: &str,
        endpoint_socket: Option<&str>,
        endpoint_kind: Option<&str>,
    ) -> Result<(), StoreError>;
    fn clear_endpoint(&self, durable_id: &str, incarnation: &str) -> Result<(), StoreError>;
    fn session_endpoint(
        &self,
        durable_id: &str,
    ) -> Result<Option<(String, String, String)>, StoreError>;

    fn register_store_extension(
        &self,
        descriptor: &StoreExtensionRegistration,
        now: i64,
        restored_at: Option<i64>,
    ) -> StoreExtensionResult<i64>;
    fn extension_call(
        &self,
        name: &str,
        op: &str,
        args: &Value,
        now: i64,
    ) -> StoreExtensionResult<Value>;
    fn session_callable_ops(&self) -> Vec<DeclaredSessionOp>;
    fn extension_session_await(
        &self,
        name: &str,
        op: &str,
        args: &Value,
        caller: &SessionCaller,
        now: i64,
    ) -> StoreExtensionResult<Value>;
    fn record_thread_creation(
        &self,
        record: &super::store_extension_facade::ThreadCreationRecord,
        now: i64,
    ) -> Result<(), StoreError>;
    /// The thread that opened `created`, as this store knows it (#15221 row 25).
    fn thread_opener(
        &self,
        created: &str,
    ) -> Result<Option<super::store_ledger_ops::ThreadOpener>, StoreError>;
    /// The openers of several threads at once, keyed by thread; a thread with none is absent.
    fn thread_openers(
        &self,
        created: &[String],
    ) -> Result<std::collections::BTreeMap<String, super::store_ledger_ops::ThreadOpener>, StoreError>;
    /// The threads `creator` opened and still opens.
    fn thread_children(
        &self,
        creator: &str,
    ) -> Result<Vec<super::store_ledger_ops::ThreadChild>, StoreError>;
    /// Hands `created` from its current opener `from` to `to`; only the opener may.
    fn hand_over_thread(
        &self,
        request: &super::store_ledger_ops::HandOverRequest,
        now: i64,
    ) -> Result<super::store_ledger_ops::HandOverResult, StoreError>;
    /// Stores one thread's metadata value (at most 4 KB as JSON, refused whole above that).
    fn set_thread_metadata(
        &self,
        durable_id: &str,
        value: &Value,
        updated_by: Option<&str>,
        now: i64,
    ) -> Result<super::store_ledger_ops::SetMetadataResult, StoreError>;
    fn thread_metadata(
        &self,
        durable_id: &str,
    ) -> Result<Option<super::store_ledger_ops::ThreadMetadata>, StoreError>;
    /// Marks that `durable_id` passed on the notice of outside send `notice_id`; true only the first time.
    fn mark_notice_seen(
        &self,
        durable_id: &str,
        notice_id: &str,
        now: i64,
    ) -> Result<bool, StoreError>;
    /// Takes back `mark_notice_seen` for a notice that could not be sent.
    fn forget_notice_seen(&self, durable_id: &str, notice_id: &str) -> Result<(), StoreError>;
}

pub type SharedGatewayStore = Arc<dyn GatewayStoreApi>;
