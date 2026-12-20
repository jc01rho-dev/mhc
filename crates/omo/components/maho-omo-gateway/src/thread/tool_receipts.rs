//! The tool-receipt wrapper of the thread tools: every tool but the two sends records its call under an idempotency key
//! before it runs and settles that record with its answer, so a retried call replays the answer instead of acting twice.
//!
//! Upstream counterpart: `thread/control/receipts.ts` (`createReceipts`) with the wrapper in `thread/tools.ts` (omo#14623
//! review H1, M4), the uncertain-create note (#14569, #14060) and `uncertainFailure`, `uncertainNote` and `noteCause` of
//! `thread/tools/internals.ts`. A send owns its idempotency in the gateway engine's receipt, written in the delivery's own
//! transaction, so `thread_send` and `thread_handoff` are not wrapped.
//!
//! The receipt book stores a hashed key and structured records (`control/receipt_record.rs`), never the caller's key or
//! input text; a named key's horizon is `RECEIPT_HORIZON_MS` (#14951). The upstream wrapper parses a call's arguments
//! before it admits the receipt, so an invalid call never leaves one. The tool bodies here validate their own arguments,
//! so a body that refuses with `invalid_arguments` releases the receipt it was admitted under (`tool_receipt_release`):
//! the same key then runs again with fixed arguments. A transport failure that upstream throws (`failed`) arrives here as
//! data carrying its message under [`THROWN_KEY`]: the receipt settles uncertain under that failure, as a throw's does.

use std::collections::{HashMap, HashSet};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};

use serde_json::{Map, Value, json};

use super::adapter::BoxFuture;
use super::constants::GATEWAY_RECEIPT_RETENTION_MS;
use super::control::create::Retrying;
use super::control::operations::error_json;
use super::control::receipt_record::{
    decode_note, decode_result, encode_note, encode_result, reruns_on_repeat, stored_key,
};
use super::control::receipt_recovery::RecoverySlots;
use super::control::receipt_refusals::{self, key_busy, key_conflict, recovery_full_refusal};
use super::control::refusal_texts::strip_provenance;
use super::errors::{ThreadToolFailure, gateway_schema_refusal, thread_tool_failure};
use super::store_api::GatewayStoreApi;
use super::store_ops::{StoreError, hash_args};
use super::store_tool_receipts::{
    ToolReceiptBegin, ToolReceiptBeginRequest, ToolReceiptScope, ToolReceiptSettleRequest,
    ToolReceiptSettlement,
};
use super::thread_row::current_result;

pub use super::control::receipt_recovery::RECEIPT_RECOVERY_MAX_KEYS;

/// The repeat horizon of a control call's idempotency key (#14951): for this long after a keyed call is admitted, a repeat
/// under the same key answers that call's first outcome and acts no second time; a repeat with other arguments is
/// `idempotency_conflict`. Receipts leave the store by time only, at this horizon. For a CONTROL, a key reused after it is
/// a new call (no holder keeps a book for it). Every answer to a call that named its key carries `receipt_expires_at`
/// (`contracts_results::with_receipt_expiry`); the SDK's keyed control calls are n/a in this fork (`sdk.rs` has none).
pub const RECEIPT_HORIZON_MS: i64 = GATEWAY_RECEIPT_RETENTION_MS;

/// The top-level key a transport failure answer carries its original message under until [`ToolReceipts::execute`] takes
/// it off: the wrapper settles such a call's receipt uncertain, as a call that threw.
pub(crate) const THROWN_KEY: &str = "thrown";

/// The four store calls the wrapper makes, behind one seam so a test can lose a reply after the store committed it.
pub trait ToolReceiptStore: Send + Sync {
    /// The clock every receipt is stamped and expired against.
    fn receipt_now(&self) -> i64;
    fn begin(&self, request: &ToolReceiptBeginRequest) -> Result<ToolReceiptBegin, StoreError>;
    fn settle(&self, request: &ToolReceiptSettleRequest) -> Result<bool, StoreError>;
    fn release(&self, scope: &ToolReceiptScope) -> Result<bool, StoreError>;
}

impl ToolReceiptStore for Arc<dyn GatewayStoreApi> {
    fn receipt_now(&self) -> i64 {
        GatewayStoreApi::now(&**self)
    }

    fn begin(&self, request: &ToolReceiptBeginRequest) -> Result<ToolReceiptBegin, StoreError> {
        self.tool_receipt_begin(request)
    }

    fn settle(&self, request: &ToolReceiptSettleRequest) -> Result<bool, StoreError> {
        self.tool_receipt_settle(request)
    }

    fn release(&self, scope: &ToolReceiptScope) -> Result<bool, StoreError> {
        self.tool_receipt_release(scope)
    }
}

/// What this process knows about the receipts it began: the recovery slots, the calls still running, the ones it could
/// not settle, the re-run reads and the stored first cause of each uncertain call it retries.
#[derive(Default)]
struct Ledger {
    slots: RecoverySlots,
    /// Receipts this process began but could not settle (the store gave up at its lock-wait bound): the row stays
    /// `prepared` under this instance, which would answer `idempotency_in_progress` forever. A retry of such a key is
    /// `idempotency_uncertain` with the note instead.
    unsettled: HashMap<String, String>,
    /// Keys a call of this instance runs: a committed reservation under such a key is that call's, not a lost one.
    running: HashSet<String>,
    /// Keys whose repeat is a read that runs again instead of replaying its recorded answer (#14951).
    rerunning: HashSet<String>,
    /// The stored note of each uncertain call this instance retries: the retry's own answer reads it with its references
    /// filled, and its receipt keeps it as stored (references, never the input).
    first_notes: HashMap<String, Option<String>>,
}

enum Admission {
    Answer(Value),
    WithoutReceipt,
    Run(Run),
}

struct Run {
    scope: ToolReceiptScope,
    key: String,
    retrying: Option<Retrying>,
    /// A repeat of a read that answered: the call runs again and its receipt is left as it was.
    rerunning: bool,
}

/// One tool surface's receipts.
pub struct ToolReceipts {
    store: Arc<dyn ToolReceiptStore>,
    ledger: Mutex<Ledger>,
}

fn failure(
    code: &str,
    message: impl Into<String>,
    next_action: impl Into<String>,
    details: Option<Value>,
) -> Value {
    error_json(thread_tool_failure(code, message, next_action, details))
}

fn is_ok(result: &Value) -> bool {
    result.get("kind").and_then(Value::as_str) == Some("ok")
}

fn error_code(result: &Value) -> Option<&str> {
    if result.get("kind").and_then(Value::as_str) != Some("error") {
        return None;
    }
    result.get("error")?.get("code")?.as_str()
}

/// A transport failure answer that still carries the message it was thrown with.
pub(crate) fn thrown(mut answer: Value, message: &str) -> Value {
    if let Some(object) = answer.as_object_mut() {
        object.insert(THROWN_KEY.to_owned(), Value::String(message.to_owned()));
    }
    answer
}

fn take_thrown(result: &mut Value) -> Option<String> {
    let message = result.as_object_mut()?.remove(THROWN_KEY)?;
    message.as_str().map(str::to_owned)
}

/// The refusal a gateway store newer than this build answers with. `StoreError::Schema` carries only the message
/// `GatewaySchemaVersionError` renders ("Gateway schema 17 is newer than this binary's supported version 16."), so its
/// two versions are read back from it.
pub(crate) fn schema_refusal(error: &StoreError) -> Option<ThreadToolFailure> {
    let StoreError::Schema(message) = error else {
        return None;
    };
    let versions: Vec<i64> = message
        .split(|character: char| !character.is_ascii_digit())
        .filter_map(|part| part.parse().ok())
        .collect();
    match versions.as_slice() {
        [found, supported, ..] => Some(gateway_schema_refusal(*found, *supported)),
        _ => None,
    }
}

/// The tools a store newer than this build still answers without a receipt: a read that changes nothing and whose answer
/// survives the missing backlog. The listing names why its backlog is absent (`read_ops.rs` `with_backlog`) instead of
/// refusing, so the receipt must not turn that store's refusal into the call's answer.
fn receipt_optional(name: &str) -> bool {
    name == "thread_list"
}

/// What a receipt records of a failed call, and so what a retry under its key replays (B8): the failure's own code,
/// never the thrown exception's text (non-disclosure, #14995).
fn failure_note(result: &Value) -> String {
    let mut note = Map::new();
    note.insert(
        "message".to_owned(),
        Value::String(error_code(result).unwrap_or("internal_error").to_owned()),
    );
    Value::Object(note).to_string()
}

/// The receipt note of a `thread_create` left uncertain (#14569): its first uncertain answer's message and details (the
/// reason, a worktree it kept, a cleanup), so a retry answers that cause and can finish what the first run made.
pub fn uncertain_note(result: &Value) -> String {
    let error = result.get("error");
    let message = error
        .and_then(|error| error.get("message"))
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut note = Map::new();
    note.insert("message".to_owned(), Value::String(message.to_owned()));
    if let Some(details) = error
        .and_then(|error| error.get("details"))
        .filter(|details| !details.is_null())
    {
        note.insert("details".to_owned(), details.clone());
    }
    Value::Object(note).to_string()
}

/// A receipt note as [`uncertain_note`] wrote it; any other note is its own message, with no details.
#[derive(Debug, Clone, PartialEq)]
pub struct NoteCause {
    pub message: String,
    pub details: Option<Map<String, Value>>,
}

pub fn note_cause(note: &str) -> NoteCause {
    if note.starts_with('{')
        && let Ok(Value::Object(parsed)) = serde_json::from_str::<Value>(note)
        && let Some(message) = parsed.get("message").and_then(Value::as_str)
    {
        let details = match parsed.get("details") {
            Some(Value::Object(details)) => Some(details.clone()),
            _ => None,
        };
        return NoteCause {
            message: message.to_owned(),
            details,
        };
    }
    NoteCause {
        message: note.to_owned(),
        details: None,
    }
}

/// The answer to an operation whose earlier run under the same key may have acted: read before retrying.
pub fn uncertain_failure(note: Option<&str>) -> Value {
    let details = note.map(|note| {
        let cause = note_cause(note);
        let mut details = Map::new();
        details.insert("error_note".to_owned(), Value::String(cause.message));
        if let Some(first) = cause.details {
            details.insert("first_cause".to_owned(), Value::Object(first));
        }
        Value::Object(details)
    });
    failure(
        "idempotency_uncertain",
        "The earlier operation may have been delivered.",
        "Read the target transcript before deciding whether to retry.",
        details,
    )
}

impl ToolReceipts {
    pub fn new(store: Arc<dyn ToolReceiptStore>) -> Arc<Self> {
        Self::with_recovery_bound(store, RECEIPT_RECOVERY_MAX_KEYS)
    }

    /// The same surface keeping at most `max_keys` waiting recovery keys, so a test can reach the bound without filling
    /// four thousand of them.
    pub fn with_recovery_bound(store: Arc<dyn ToolReceiptStore>, max_keys: usize) -> Arc<Self> {
        Arc::new(Self {
            store,
            ledger: Mutex::new(Ledger {
                slots: RecoverySlots::new(max_keys),
                ..Ledger::default()
            }),
        })
    }

    fn ledger(&self) -> MutexGuard<'_, Ledger> {
        self.ledger.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn max_keys(&self) -> usize {
        self.ledger().slots.max_keys()
    }

    /// Runs `body` as the receipted call `name` of `caller_id`: admitted once under its idempotency key (`idempotency_key`
    /// in `args`, else `call:<call_id>`), settled with its answer. `body` takes the earlier uncertain run it resumes, set
    /// only for a `thread_create` retried under a key whose first run may have made its thread (#14060).
    pub async fn execute<F>(
        &self,
        name: &str,
        call_id: &str,
        caller_id: &str,
        args: Value,
        body: F,
    ) -> Value
    where
        F: FnOnce(Option<Retrying>) -> BoxFuture<Value> + Send,
    {
        let mut answer = self
            .execute_inner(name, call_id, caller_id, args, body)
            .await;
        // A template record (`refusal_texts`) is the receipt's, never the caller's.
        strip_provenance(&mut answer);
        answer
    }

    async fn execute_inner<F>(
        &self,
        name: &str,
        call_id: &str,
        caller_id: &str,
        args: Value,
        body: F,
    ) -> Value
    where
        F: FnOnce(Option<Retrying>) -> BoxFuture<Value> + Send,
    {
        // Querying the outcome of an earlier delivery reads no conversation and writes no receipt of its own.
        if name == "thread_read"
            && args.get("delivery_id").is_some_and(Value::is_string)
            && args.get("thread").is_some_and(Value::is_string)
        {
            let mut answer = body(None).await;
            take_thrown(&mut answer);
            return answer;
        }
        let run = match self.admit(name, call_id, caller_id, &args) {
            Admission::Answer(answer) => return answer,
            // A listing a store newer than this build still answers runs unrecorded: the backlog is an optional detail
            // of the listing and a receipt only replays an answer that a read never changes.
            Admission::WithoutReceipt => {
                let mut answer = body(None).await;
                take_thrown(&mut answer);
                return answer;
            }
            Admission::Run(run) => run,
        };
        if !run.rerunning {
            self.ledger().running.insert(run.key.clone());
        }
        let retrying = run.retrying.clone();
        let mut result = body(run.retrying.clone()).await;
        let thrown = take_thrown(&mut result);
        self.settle(name, &run, retrying.as_ref(), &result, thrown, &args);
        if !run.rerunning {
            self.ledger().running.remove(&run.key);
        }
        result
    }

    fn admit(&self, name: &str, call_id: &str, caller_id: &str, args: &Value) -> Admission {
        let explicit = args
            .get("idempotency_key")
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|key| !key.is_empty());
        let scope = ToolReceiptScope {
            principal: format!("session:{caller_id}"),
            operation: name.to_owned(),
            idempotency_key: explicit.map_or_else(|| format!("call:{call_id}"), str::to_owned),
        };
        // The store keeps the key as its digest over the scope (#16076); this instance's own maps key by the same hash,
        // so no caller key text is held here either (#14951).
        let key = stored_key(&scope.principal, &scope.operation, &scope.idempotency_key);
        let at = self.store.receipt_now();
        {
            // The slot is taken before the admission, so overlapping calls cannot all pass the check.
            let max_keys = self.max_keys();
            let mut ledger = self.ledger();
            if !ledger.slots.recoverable(&key, at)
                && !ledger.slots.admitting(&key)
                && ledger.slots.full(at)
            {
                return Admission::Answer(recovery_full_refusal(max_keys));
            }
            ledger.slots.take(&key);
        }
        let begun = self.store.begin(&ToolReceiptBeginRequest {
            scope: scope.clone(),
            now: at,
            args_hash: hash_args(args),
            retry_uncertain: name == "thread_create",
        });
        let mut admission = match begun {
            Ok(admission) => {
                self.ledger().slots.release(&key);
                admission
            }
            Err(error) => {
                // Nothing has run yet, so a store that cannot admit the receipt fails the call as data: the store lock
                // held past its wait bound is `overloaded`, a store newer than this build its schema refusal, any other
                // failure `internal_error` (fixed text, never the store's message; #14995).
                let locked = error.is_lock_wait_exceeded();
                let refusal = schema_refusal(&error);
                {
                    let mut ledger = self.ledger();
                    // A store that gave up waiting on its lock may still commit the row its worker was writing: the key
                    // holds a recovery slot exactly as a lost reply does.
                    if refusal.is_none() {
                        ledger
                            .slots
                            .remember(&key, at + GATEWAY_RECEIPT_RETENTION_MS);
                    }
                    ledger.slots.release(&key);
                }
                let answer = if locked {
                    receipt_refusals::store_locked()
                } else if let Some(refusal) = refusal {
                    if receipt_optional(name) {
                        return Admission::WithoutReceipt;
                    }
                    error_json(refusal)
                } else {
                    receipt_refusals::store_failed()
                };
                return Admission::Answer(answer);
            }
        };
        {
            // The store committed this key's reservation for a call whose reply was lost, so nothing ran under it: the
            // call resumes as the reservation it found, a recovery keeping its first cause (#14623 review round 2 H1).
            let mut ledger = self.ledger();
            let resumes = matches!(admission, ToolReceiptBegin::InProgress { .. })
                && ledger.slots.recoverable(&key, at)
                && !ledger.running.contains(&key)
                && !ledger.unsettled.contains_key(&key);
            if resumes {
                admission = match admission {
                    ToolReceiptBegin::InProgress { recovery: None } => ToolReceiptBegin::Accepted,
                    ToolReceiptBegin::InProgress {
                        recovery: Some(recovery),
                    } => ToolReceiptBegin::Retry {
                        error_note: Some(recovery.error_note),
                    },
                    other => other,
                };
            }
            ledger.slots.forget(&key);
        }
        match admission {
            ToolReceiptBegin::Replay { result } => {
                if reruns_on_repeat(name, &result) {
                    // A keyed read records no content: a repeat with the same fingerprint runs the read again (#14951).
                    self.ledger().rerunning.insert(key.clone());
                    return Admission::Run(Run {
                        scope,
                        key,
                        retrying: None,
                        rerunning: true,
                    });
                }
                let decoded = decode_result(&result, args);
                let mut result = current_result(decoded);
                if name == "thread_create"
                    && is_ok(&result)
                    && let Some(object) = result.as_object_mut()
                {
                    object.insert("deduplicated".to_owned(), Value::Bool(true));
                }
                Admission::Answer(result)
            }
            ToolReceiptBegin::Conflict => Admission::Answer(key_conflict()),
            ToolReceiptBegin::InProgress { .. } => {
                let note = self.ledger().unsettled.get(&key).cloned();
                Admission::Answer(key_busy(note.as_deref()))
            }
            // #14060: a thread_create that failed after the host made its thread may recover by re-running it; the
            // create itself refuses unless it finds that thread. The store reserved the receipt for this retry alone
            // (#14623 H1), so its answer settles it like a new call's.
            ToolReceiptBegin::Uncertain { error_note } => {
                let note = decode_note(error_note.as_deref(), args);
                Admission::Answer(uncertain_failure(note.as_deref()))
            }
            ToolReceiptBegin::Retry { error_note } => {
                let decoded = decode_note(error_note.as_deref(), args);
                self.ledger().first_notes.insert(key.clone(), error_note);
                Admission::Run(Run {
                    scope,
                    key,
                    retrying: Some(Retrying {
                        error_note: decoded,
                    }),
                    rerunning: false,
                })
            }
            ToolReceiptBegin::Accepted => Admission::Run(Run {
                scope,
                key,
                retrying: None,
                rerunning: false,
            }),
        }
    }

    fn settle(
        &self,
        name: &str,
        run: &Run,
        retrying: Option<&Retrying>,
        result: &Value,
        thrown: Option<String>,
        input: &Value,
    ) {
        let key = &run.key;
        // A create that may have made its thread (its open's reply was lost) has no answer yet: its receipt stays
        // uncertain, so a retry under the key runs the create again, which finds that thread or answers uncertain again
        // (#14060). The note keeps the first uncertain answer's cause (#14569); a retry that fails in any way has not
        // settled what the first run made, so its receipt stays uncertain under that same note and its error is never
        // replayed as final.
        let undecided = (name == "thread_create"
            && error_code(result).is_some()
            && (error_code(result) == Some("idempotency_uncertain") || retrying.is_some()))
        .then(|| {
            let first = if retrying.is_some() {
                self.ledger().first_notes.get(key).cloned().flatten()
            } else {
                None
            };
            first.unwrap_or_else(|| encode_note(result.get("error").unwrap_or(&Value::Null), input))
        });
        self.ledger().first_notes.remove(key);
        if self.ledger().rerunning.remove(key) {
            return;
        }
        let record = encode_result(name, result, input);
        if thrown.is_none()
            && retrying.is_none()
            && undecided.is_none()
            && error_code(result) == Some("invalid_arguments")
        {
            // Refused before anything ran: no answer to keep, and the key may be used again with fixed arguments.
            if self.store.release(&run.scope).is_err() {
                self.unrecorded(key, "the call was refused");
            }
            return;
        }
        let settlement = match (thrown, undecided) {
            // The call threw after it was admitted: it may have acted, so its receipt records the failure as uncertain
            // under its code, never the exception's text (B8).
            (Some(_message), _) => ToolReceiptSettlement::Uncertain {
                error_note: failure_note(result),
            },
            (None, Some(note)) => ToolReceiptSettlement::Uncertain { error_note: note },
            (None, None) => ToolReceiptSettlement::Completed { result: record },
        };
        let settled = self.store.settle(&ToolReceiptSettleRequest {
            scope: run.scope.clone(),
            now: self.store.receipt_now(),
            settlement,
        });
        if !matches!(settled, Ok(true)) {
            self.unrecorded(key, "the call ran");
        }
    }

    fn unrecorded(&self, key: &str, what: &str) {
        self.ledger().unsettled.insert(
            key.to_owned(),
            format!("{what}, and its receipt could not be recorded."),
        );
    }
}
