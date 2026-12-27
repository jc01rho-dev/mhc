//! Every statement the gateway store runs.
//!
//! Upstream counterpart: `thread/gateway/store-ops.ts`.
//!
//! Wake protocol, sender half (`enqueue`): `BEGIN IMMEDIATE` takes the store's single write lock, the
//! row, receipt, causal edge and budgets are written, the target's inbox marker is created while the
//! lock is still held, then `COMMIT`. A receiver whose inbox watcher fires on the marker starts its
//! drain with its own `BEGIN IMMEDIATE` (`reconcile`), which cannot succeed until this transaction is
//! fully published or fully rolled back.

pub type AfterCommitCallback = Mutex<Option<Vec<Box<dyn FnOnce() + Send>>>>;
use std::collections::{BTreeMap, HashSet};
use std::path::Path;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use maho_omo_agent_home::{
    PlatformFacts, StoreLocator, SystemPlatformFacts, account_homes, is_dev_build_runtime,
    is_shared_agent_dir, is_shared_store_file, process_env,
};
use rusqlite::Connection;
use rusqlite::types::Value as SqliteValue;
use serde_json::Value;

use super::address_book::find_disk_sessions;
use super::backlog::{BacklogCheck, backlog_refusal};
use super::constants::{
    GATEWAY_RECEIPT_RETENTION_MS, MAX_CAUSAL_DELIVERIES, MAX_HOPS, PAIR_BUCKET_BURST,
    PAIR_BUCKET_REFILL_MS, QUEUED_TTL_MS, RETENTION_SWEEP_BATCH, ROOT_LIFETIME_MS,
    SESSION_CONTROL_DELIVERY_TYPE, is_durable_id,
};
use super::errors::pair_loop_guard_message;
use super::provenance_record::is_provenance;
use super::schema::{
    GATEWAY_MIGRATIONS, GATEWAY_READER_FLOOR_KEY, GatewaySchemaVersionError, gateway_reader_floor,
    gateway_table_rebuild,
};
use super::types::{
    ClaimLostReason, ClaimOutcome, ClaimRequest, DeliveryRow, DeliveryState, DeliveryTransition,
    EffectiveLane, EnqueueOutcome, EnqueueRequest, EnvelopeOrigin, GatewayDeliveryMode,
    GatewayStoreConfig, GatewayStoreEvent, GatewayStoreStats, IntakeOutcome, IntakeRecord,
    IntakeRequest, OutcomeRecord, ProcessIdentity, ReceiptOutcome, ReceiptRef,
    ReceiptRefusalReason, ReconcileOutcome, ReconcileRequest, RecordOutcomeRequest, RefusalNotice,
    RefusalReason, StoredDeliveryEnvelope,
};
use crate::paths::{gateway_database_path, gateway_inbox_directory, gateway_root_directory};

pub type SqlRow = BTreeMap<String, Value>;
pub type SqlParams = Vec<SqliteValue>;

/// The one failure a store operation gives up with when another process keeps the write lock past
/// `GATEWAY_LOCK_WAIT_MAX_MS`.
pub const LOCK_WAIT_EXCEEDED_CODE: &str = "gateway_lock_wait_exceeded";

#[derive(Debug, thiserror::Error)]
pub enum StoreError {
    #[error("{0}")]
    Sql(#[from] rusqlite::Error),
    #[error("{0}")]
    LockWait(String),
    #[error("{0}")]
    Schema(String),
    /// A migration that would leave the store inconsistent or that this build must not run; the store stays where it
    /// was.
    #[error("{0}")]
    Migration(String),
    #[error("{0}")]
    Message(String),
}

impl StoreError {
    pub fn lock_wait_exceeded(op: &str, waited_ms: u64, limit_ms: u64) -> Self {
        Self::LockWait(format!(
            "gateway store lock wait exceeded: {op} waited {waited_ms} ms for the write lock (limit {limit_ms} ms); another process holds it"
        ))
    }

    pub fn code(&self) -> &'static str {
        match self {
            Self::LockWait(_) => LOCK_WAIT_EXCEEDED_CODE,
            Self::Schema(_) => "gateway_schema_too_new",
            Self::Migration(_) => "gateway_migration_failed",
            _ => "internal_error",
        }
    }

    pub fn is_lock_wait_exceeded(&self) -> bool {
        matches!(self, Self::LockWait(_))
    }

    pub fn message(&self) -> String {
        self.to_string()
    }
}

impl From<GatewaySchemaVersionError> for StoreError {
    fn from(error: GatewaySchemaVersionError) -> Self {
        Self::Schema(error.to_string())
    }
}

pub fn v_str(value: impl Into<String>) -> SqliteValue {
    SqliteValue::Text(value.into())
}

pub fn v_opt_str(value: Option<impl Into<String>>) -> SqliteValue {
    value.map_or(SqliteValue::Null, |value| SqliteValue::Text(value.into()))
}

pub fn v_i64(value: i64) -> SqliteValue {
    SqliteValue::Integer(value)
}

pub fn v_opt_i64(value: Option<i64>) -> SqliteValue {
    value.map_or(SqliteValue::Null, SqliteValue::Integer)
}

fn json_value(value: &Value) -> Value {
    value.clone()
}

/// The statements a store operation runs, behind one seam so extension code can share them.
pub trait SqlAccess {
    fn exec(&self, sql: &str) -> Result<(), StoreError>;
    fn run(&self, sql: &str, params: &[SqliteValue]) -> Result<usize, StoreError>;
    fn one(&self, sql: &str, params: &[SqliteValue]) -> Result<Option<SqlRow>, StoreError>;
    fn all(&self, sql: &str, params: &[SqliteValue]) -> Result<Vec<SqlRow>, StoreError>;
}

fn row_to_map(row: &rusqlite::Row<'_>, columns: &[String]) -> Result<SqlRow, StoreError> {
    let mut mapped = SqlRow::new();
    for (index, name) in columns.iter().enumerate() {
        let value = match row.get_ref(index)? {
            rusqlite::types::ValueRef::Null => Value::Null,
            rusqlite::types::ValueRef::Integer(number) => Value::from(number),
            rusqlite::types::ValueRef::Real(number) => Value::from(number),
            rusqlite::types::ValueRef::Text(bytes) => {
                Value::from(String::from_utf8_lossy(bytes).into_owned())
            }
            rusqlite::types::ValueRef::Blob(bytes) => Value::from(bytes.to_vec()),
        };
        mapped.insert(name.clone(), value);
    }
    Ok(mapped)
}

impl SqlAccess for StoreContext {
    fn exec(&self, sql: &str) -> Result<(), StoreError> {
        self.conn.execute_batch(sql)?;
        Ok(())
    }

    fn run(&self, sql: &str, params: &[SqliteValue]) -> Result<usize, StoreError> {
        end_read_snapshot(self)?;
        let changed = self
            .conn
            .execute(sql, rusqlite::params_from_iter(params.iter()))?;
        self.stats
            .writes
            .fetch_add(changed as i64, Ordering::Relaxed);
        Ok(changed)
    }

    fn one(&self, sql: &str, params: &[SqliteValue]) -> Result<Option<SqlRow>, StoreError> {
        let mut statement = self.conn.prepare(sql)?;
        let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let mut rows = statement.query(rusqlite::params_from_iter(params.iter()))?;
        match rows.next()? {
            Some(row) => Ok(Some(row_to_map(row, &columns)?)),
            None => Ok(None),
        }
    }

    fn all(&self, sql: &str, params: &[SqliteValue]) -> Result<Vec<SqlRow>, StoreError> {
        let mut statement = self.conn.prepare(sql)?;
        let columns: Vec<String> = statement.column_names().map(str::to_owned).collect();
        let mut rows = statement.query(rusqlite::params_from_iter(params.iter()))?;
        let mut collected = Vec::new();
        while let Some(row) = rows.next()? {
            collected.push(row_to_map(row, &columns)?);
        }
        Ok(collected)
    }
}

pub fn row_str(row: &SqlRow, key: &str) -> String {
    row.get(key)
        .map(|value| match value {
            Value::String(text) => text.clone(),
            other => other.to_string(),
        })
        .unwrap_or_default()
}

pub fn row_opt_str(row: &SqlRow, key: &str) -> Option<String> {
    match row.get(key) {
        None | Some(Value::Null) => None,
        Some(Value::String(text)) => Some(text.clone()),
        Some(other) => Some(other.to_string()),
    }
}

pub fn row_i64(row: &SqlRow, key: &str) -> i64 {
    match row.get(key) {
        Some(Value::Number(number)) => number
            .as_i64()
            .or_else(|| number.as_f64().map(|value| value as i64))
            .unwrap_or(0),
        Some(Value::String(text)) => text.parse().unwrap_or(0),
        _ => 0,
    }
}

pub fn row_opt_i64(row: &SqlRow, key: &str) -> Option<i64> {
    match row.get(key) {
        None | Some(Value::Null) => None,
        _ => Some(row_i64(row, key)),
    }
}

/// A store context: one connection, its configuration and the transaction-local side effects.
pub struct StoreContext {
    pub conn: Connection,
    pub config: GatewayStoreConfig,
    pub self_identity: ProcessIdentity,
    pub stats: GatewayStoreStatsCounters,
    events: Mutex<Vec<GatewayStoreEvent>>,
    after_commit: AfterCommitCallback,
    after_rollback: AfterCommitCallback,
    /// Whether an op's checked read snapshot is open on `conn` (omo#14622 review M7).
    read_snapshot: AtomicBool,
}

#[derive(Debug, Default)]
pub struct GatewayStoreStatsCounters {
    writes: AtomicI64,
    marker_unlinks: AtomicI64,
    transactions: AtomicI64,
}

impl GatewayStoreStatsCounters {
    pub fn snapshot(&self) -> GatewayStoreStats {
        GatewayStoreStats {
            writes: self.writes.load(Ordering::Relaxed),
            marker_unlinks: self.marker_unlinks.load(Ordering::Relaxed),
            transactions: self.transactions.load(Ordering::Relaxed),
        }
    }
}

impl StoreContext {
    pub fn new(
        conn: Connection,
        config: GatewayStoreConfig,
        self_identity: ProcessIdentity,
    ) -> Self {
        Self {
            conn,
            config,
            self_identity,
            stats: GatewayStoreStatsCounters::default(),
            events: Mutex::new(Vec::new()),
            after_commit: Mutex::new(None),
            after_rollback: Mutex::new(None),
            read_snapshot: AtomicBool::new(false),
        }
    }

    pub fn emit(&self, event: GatewayStoreEvent) {
        if let Ok(mut events) = self.events.lock() {
            events.push(event);
        }
    }

    pub fn drain_events(&self) -> Vec<GatewayStoreEvent> {
        self.events
            .lock()
            .map(|mut events| std::mem::take(&mut *events))
            .unwrap_or_default()
    }

    pub fn joining_transaction(&self) -> bool {
        self.after_commit
            .lock()
            .map(|state| state.is_some())
            .unwrap_or(false)
    }

    fn push_after_commit(&self, effect: Box<dyn FnOnce() + Send>) {
        if let Ok(mut state) = self.after_commit.lock()
            && let Some(effects) = state.as_mut()
        {
            effects.push(effect);
        }
    }

    fn push_after_rollback(&self, effect: Box<dyn FnOnce() + Send>) {
        if let Ok(mut state) = self.after_rollback.lock()
            && let Some(effects) = state.as_mut()
        {
            effects.push(effect);
        }
    }

    pub fn stats(&self) -> GatewayStoreStats {
        self.stats.snapshot()
    }
}

/// The agent directory the inbox markers live under.
fn agent_dir(ctx: &StoreContext) -> &Path {
    Path::new(&ctx.config.agent_dir)
}

fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error.sqlite_error_code(),
        Some(rusqlite::ErrorCode::DatabaseBusy) | Some(rusqlite::ErrorCode::DatabaseLocked)
    )
}

/// `BEGIN IMMEDIATE`, retried once per busy timeout until the lock is taken or the total wait is spent.
pub fn begin_immediate(
    ctx: &StoreContext,
    op: &str,
    retry_until_locked: bool,
) -> Result<bool, StoreError> {
    if ctx.joining_transaction() {
        ctx.exec("SAVEPOINT gateway_enqueue")?;
        return Ok(true);
    }
    end_read_snapshot(ctx)?;
    let started = Instant::now();
    loop {
        match ctx.conn.execute_batch("BEGIN IMMEDIATE") {
            Ok(()) => {
                ctx.stats.transactions.fetch_add(1, Ordering::Relaxed);
                // A newer binary may have migrated the store after this one opened it (omo#14622 review M5): a
                // store this binary no longer meets is refused under the lock, before anything is written.
                if let Err(error) = schema_version(ctx) {
                    rollback_quietly(ctx);
                    return Err(error);
                }
                return Ok(true);
            }
            Err(error) if is_busy(&error) => {
                ctx.emit(GatewayStoreEvent::Busy { op: op.to_owned() });
                if !retry_until_locked {
                    return Ok(false);
                }
                let waited = started.elapsed().as_millis() as u64;
                if waited + 2 * ctx.config.busy_timeout_ms > ctx.config.lock_wait_max_ms {
                    ctx.emit(GatewayStoreEvent::LockWaitExceeded {
                        op: op.to_owned(),
                        waited_ms: waited as i64,
                    });
                    return Err(StoreError::lock_wait_exceeded(
                        op,
                        waited,
                        ctx.config.lock_wait_max_ms,
                    ));
                }
                std::thread::sleep(Duration::from_millis(ctx.config.busy_timeout_ms));
            }
            Err(error) => return Err(error.into()),
        }
    }
}

pub fn rollback_quietly(ctx: &StoreContext) {
    let _ = ctx.conn.execute_batch(if ctx.joining_transaction() {
        "ROLLBACK TO gateway_enqueue; RELEASE gateway_enqueue"
    } else {
        "ROLLBACK"
    });
}

/// Runs one store op inside the read snapshot its schema check opens (omo#14622 review M4, M7): a migration another
/// process commits after the check stays invisible to the op's reads, so they never meet a schema the check did not
/// accept. A write leaves the snapshot first (`begin_immediate`, `SqlAccess::run`) and is checked again under its
/// write lock. An op that already runs inside a transaction checks the schema and runs as it is.
pub fn in_checked_snapshot<T>(
    ctx: &StoreContext,
    body: impl FnOnce() -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    if !ctx.conn.is_autocommit() {
        schema_version(ctx)?;
        return body();
    }
    ctx.exec("BEGIN")?;
    ctx.read_snapshot.store(true, Ordering::Relaxed);
    let result = schema_version(ctx).and_then(|_| body());
    let ended = end_read_snapshot(ctx);
    let value = result?;
    ended?;
    Ok(value)
}

/// Ends the read snapshot an op opened, when it is still open; the snapshot only ever read, so its commit cannot
/// meet a write conflict.
fn end_read_snapshot(ctx: &StoreContext) -> Result<(), StoreError> {
    if ctx.read_snapshot.swap(false, Ordering::Relaxed) && !ctx.conn.is_autocommit() {
        ctx.conn.execute_batch("COMMIT")?;
    }
    Ok(())
}

/// Runs `body` inside the store's write transaction (or the joined outer one).
pub fn transaction<T>(
    ctx: &StoreContext,
    op: &str,
    body: impl FnOnce() -> Result<T, StoreError>,
) -> Result<T, StoreError> {
    if ctx.joining_transaction() {
        return body();
    }
    begin_immediate(ctx, op, true)?;
    match body() {
        Ok(value) => {
            ctx.conn.execute_batch("COMMIT")?;
            Ok(value)
        }
        Err(error) => {
            rollback_quietly(ctx);
            Err(error)
        }
    }
}

fn create_marker(
    ctx: &StoreContext,
    target_durable_id: &str,
    delivery_id: &str,
    allow_existing: bool,
) -> Result<std::path::PathBuf, StoreError> {
    let directory = gateway_inbox_directory(agent_dir(ctx), target_durable_id);
    std::fs::create_dir_all(&directory).map_err(|error| StoreError::Message(error.to_string()))?;
    let path = directory.join(delivery_id);
    match std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&path)
    {
        Ok(mut file) => {
            use std::io::Write;
            let payload = serde_json::json!({ "pid": ctx.self_identity.pid, "process_start_time": ctx.self_identity.process_start_time });
            let _ = file.write_all(payload.to_string().as_bytes());
        }
        Err(error) if allow_existing && error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Ok(path);
        }
        Err(error) => return Err(StoreError::Message(error.to_string())),
    }
    let rollback_path = path.clone();
    ctx.push_after_rollback(Box::new(move || {
        let _ = std::fs::remove_file(&rollback_path);
    }));
    Ok(path)
}

pub fn unlink_marker(ctx: &StoreContext, target_durable_id: &str, delivery_id: &str) {
    if ctx.joining_transaction() {
        let path = gateway_inbox_directory(agent_dir(ctx), target_durable_id).join(delivery_id);
        ctx.push_after_commit(Box::new(move || {
            let _ = std::fs::remove_file(&path);
        }));
        return;
    }
    let path = gateway_inbox_directory(agent_dir(ctx), target_durable_id).join(delivery_id);
    match std::fs::remove_file(&path) {
        Ok(()) => {
            ctx.stats.marker_unlinks.fetch_add(1, Ordering::Relaxed);
        }
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
        Err(_) => {}
    }
}

fn marker_names(ctx: &StoreContext, target_durable_id: &str) -> Vec<String> {
    let directory = gateway_inbox_directory(agent_dir(ctx), target_durable_id);
    let Ok(entries) = std::fs::read_dir(directory) else {
        return Vec::new();
    };
    entries
        .filter_map(Result::ok)
        .filter_map(|entry| entry.file_name().to_str().map(str::to_owned))
        .filter(|name| !name.starts_with('.'))
        .collect()
}

const DELIVERY_COLUMNS: &[&str] = &[
    "delivery_id",
    "target_durable_id",
    "seq",
    "sender",
    "sender_turn",
    "envelope",
    "body",
    "bytes",
    "mode_requested",
    "mode_effective",
    "expected_turn_id",
    "state",
    "reason",
    "admitted_by",
    "claimed_at",
    "attempt",
    "admission_kind",
    "wait_kind",
    "turn_epoch",
    "root_id",
    "hop",
    "created_at",
    "updated_at",
    "expires_at",
    "ledger_id",
    "verbatim_text",
    "verbatim_display_text",
    "collapse_key",
    "reserved_turn_epoch",
];

pub const OPEN_STATES: &str = "('queued', 'admitting', 'admitted')";

/// The id the engine's ledger knows a row by: its ledger id when it was taken in from another device, else its row id
/// (omo#13037).
pub fn engine_key(row: &DeliveryRow) -> &str {
    row.ledger_id.as_deref().unwrap_or(&row.delivery_id)
}

fn row_from_record(record: &SqlRow) -> DeliveryRow {
    let envelope: StoredDeliveryEnvelope = serde_json::from_str(&row_str(record, "envelope"))
        .unwrap_or(StoredDeliveryEnvelope {
            provenance: None,
            origin: super::types::EnvelopeOrigin::Session {
                session: String::new(),
            },
            actor: String::new(),
            via: Vec::new(),
            root_id: String::new(),
            hop: 0,
            delivery_id: String::new(),
            notice: None,
        });
    DeliveryRow {
        delivery_id: row_str(record, "delivery_id"),
        target_durable_id: row_str(record, "target_durable_id"),
        seq: row_i64(record, "seq"),
        sender: row_str(record, "sender"),
        sender_turn: row_opt_str(record, "sender_turn"),
        envelope,
        body: row_str(record, "body"),
        bytes: row_i64(record, "bytes"),
        mode_requested: super::types::GatewayDeliveryMode::parse(&row_str(
            record,
            "mode_requested",
        ))
        .unwrap_or(super::types::GatewayDeliveryMode::Auto),
        mode_effective: row_opt_str(record, "mode_effective")
            .and_then(|lane| EffectiveLane::parse(&lane)),
        expected_turn_id: row_opt_i64(record, "expected_turn_id"),
        state: DeliveryState::parse(&row_str(record, "state")).unwrap_or(DeliveryState::Queued),
        reason: row_opt_str(record, "reason"),
        admitted_by: row_opt_str(record, "admitted_by")
            .and_then(|json| serde_json::from_str(&json).ok()),
        claimed_at: row_opt_i64(record, "claimed_at"),
        attempt: row_i64(record, "attempt"),
        admission_kind: row_opt_str(record, "admission_kind"),
        wait_kind: row_opt_str(record, "wait_kind").filter(|kind| kind == "approval"),
        turn_epoch: row_opt_i64(record, "turn_epoch"),
        root_id: row_str(record, "root_id"),
        hop: row_i64(record, "hop"),
        created_at: row_i64(record, "created_at"),
        updated_at: row_i64(record, "updated_at"),
        expires_at: row_i64(record, "expires_at"),
        ledger_id: row_opt_str(record, "ledger_id"),
        verbatim_text: row_opt_str(record, "verbatim_text"),
        verbatim_display_text: row_opt_str(record, "verbatim_display_text"),
        collapse_key: row_opt_str(record, "collapse_key"),
        reserved_turn_epoch: row_opt_i64(record, "reserved_turn_epoch"),
    }
}

pub(crate) fn select_rows(
    ctx: &StoreContext,
    where_clause: &str,
    params: &[SqliteValue],
    order_by: Option<&str>,
) -> Result<Vec<DeliveryRow>, StoreError> {
    let sql = format!(
        "SELECT {} FROM deliveries WHERE {where_clause}{}",
        DELIVERY_COLUMNS.join(", "),
        order_by
            .map(|order| format!(" ORDER BY {order}"))
            .unwrap_or_default()
    );
    Ok(ctx.all(&sql, params)?.iter().map(row_from_record).collect())
}

pub fn select_row(
    ctx: &StoreContext,
    delivery_id: &str,
) -> Result<Option<DeliveryRow>, StoreError> {
    Ok(
        select_rows(ctx, "delivery_id = ?", &[v_str(delivery_id)], None)?
            .into_iter()
            .next(),
    )
}

pub fn queue_position(ctx: &StoreContext, row: &DeliveryRow) -> Result<i64, StoreError> {
    if !row.state.is_open() {
        return Ok(0);
    }
    let found = ctx.one(
        &format!("SELECT COUNT(*) AS n FROM deliveries WHERE target_durable_id = ? AND state IN {OPEN_STATES} AND seq <= ?"),
        &[v_str(&row.target_durable_id), v_i64(row.seq)],
    )?;
    Ok(found.as_ref().map(|row| row_i64(row, "n")).unwrap_or(1))
}

fn allocate_seq(ctx: &StoreContext, target_durable_id: &str) -> Result<i64, StoreError> {
    let meta = ctx.one(
        "SELECT next_seq FROM session_meta WHERE durable_id = ?",
        &[v_str(target_durable_id)],
    )?;
    let seq = match meta {
        Some(meta) => row_i64(&meta, "next_seq"),
        None => ctx
            .one(
                "SELECT COALESCE(MAX(seq), 0) + 1 AS m FROM deliveries WHERE target_durable_id = ?",
                &[v_str(target_durable_id)],
            )?
            .as_ref()
            .map(|row| row_i64(row, "m"))
            .unwrap_or(1),
    };
    ctx.run(
        "INSERT INTO session_meta (durable_id, next_seq) VALUES (?, ?) ON CONFLICT(durable_id) DO UPDATE SET next_seq = excluded.next_seq",
        &[v_str(target_durable_id), v_i64(seq + 1)],
    )?;
    Ok(seq)
}

fn insert_delivery(ctx: &StoreContext, row: &DeliveryRow) -> Result<(), StoreError> {
    let placeholders = DELIVERY_COLUMNS
        .iter()
        .map(|_| "?")
        .collect::<Vec<_>>()
        .join(", ");
    let sql = format!(
        "INSERT INTO deliveries ({}) VALUES ({placeholders})",
        DELIVERY_COLUMNS.join(", ")
    );
    let envelope = serde_json::to_string(&row.envelope).unwrap_or_else(|_| "{}".to_owned());
    let admitted_by = row
        .admitted_by
        .as_ref()
        .and_then(|identity| serde_json::to_string(identity).ok());
    ctx.run(
        &sql,
        &[
            v_str(&row.delivery_id),
            v_str(&row.target_durable_id),
            v_i64(row.seq),
            v_str(&row.sender),
            v_opt_str(row.sender_turn.clone()),
            v_str(envelope),
            v_str(&row.body),
            v_i64(row.bytes),
            v_str(row.mode_requested.as_str()),
            v_opt_str(row.mode_effective.map(EffectiveLane::as_str)),
            v_opt_i64(row.expected_turn_id),
            v_str(row.state.as_str()),
            v_opt_str(row.reason.clone()),
            v_opt_str(admitted_by),
            v_opt_i64(row.claimed_at),
            v_i64(row.attempt),
            v_opt_str(row.admission_kind.clone()),
            v_opt_str(row.wait_kind.clone()),
            v_opt_i64(row.turn_epoch),
            v_str(&row.root_id),
            v_i64(row.hop),
            v_i64(row.created_at),
            v_i64(row.updated_at),
            v_i64(row.expires_at),
            v_opt_str(row.ledger_id.clone()),
            v_opt_str(row.verbatim_text.clone()),
            v_opt_str(row.verbatim_display_text.clone()),
            v_opt_str(row.collapse_key.clone()),
            v_opt_i64(row.reserved_turn_epoch),
        ],
    )?;
    Ok(())
}

fn args_hash(value: &Value) -> String {
    use sha2::Digest;
    let mut hasher = sha2::Sha256::new();
    hasher.update(serde_json::to_vec(value).unwrap_or_default());
    format!("{:x}", hasher.finalize())
}

/// A unique id for a row the gateway creates: the process, the clock and a counter, hashed.
pub fn new_id(prefix: &str) -> String {
    use sha2::Digest;
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let counter = COUNTER.fetch_add(1, Ordering::Relaxed);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_nanos())
        .unwrap_or(0);
    let mut hasher = sha2::Sha256::new();
    hasher.update(std::process::id().to_le_bytes());
    hasher.update(nanos.to_le_bytes());
    hasher.update(counter.to_le_bytes());
    let digest = format!("{:x}", hasher.finalize());
    format!("{prefix}-{}", &digest[..32])
}

pub fn hash_args(value: &Value) -> String {
    args_hash(value)
}

/// The reader floor the binary that migrated the store recorded with its version (omo#14382). Fails closed: a store
/// without `gateway_meta`, or a value that is not a plain positive integer ("", " 14", "-1", "1e1", "14.0"), has none.
fn stored_reader_floor(ctx: &StoreContext) -> Result<Option<i64>, StoreError> {
    let tables = ctx
        .one(
            "SELECT count(*) AS n FROM sqlite_master WHERE type = 'table' AND name = 'gateway_meta'",
            &[],
        )?
        .as_ref()
        .map(|row| row_i64(row, "n"))
        .unwrap_or(0);
    if tables == 0 {
        return Ok(None);
    }
    let found = ctx.one(
        "SELECT value FROM gateway_meta WHERE key = ?",
        &[v_str(GATEWAY_READER_FLOOR_KEY)],
    )?;
    Ok(found.and_then(|row| row.get("value").and_then(reader_floor_value)))
}

fn reader_floor_value(value: &Value) -> Option<i64> {
    match value {
        Value::Number(number) => number.as_i64().filter(|floor| *floor > 0),
        Value::String(text) => {
            let plain = text.bytes().next().is_some_and(|first| first != b'0')
                && text.bytes().all(|byte| byte.is_ascii_digit());
            if plain { text.parse().ok() } else { None }
        }
        _ => None,
    }
}

/// The store's schema version. A store newer than this binary stays usable when the binary that migrated it recorded
/// a reader floor this binary meets (omo#14382); otherwise, or with no floor recorded, it is refused typed.
pub fn schema_version(ctx: &StoreContext) -> Result<i64, StoreError> {
    let version = ctx
        .one("SELECT user_version FROM pragma_user_version()", &[])?
        .as_ref()
        .map(|row| row_i64(row, "user_version"))
        .unwrap_or(0);
    let supported = GATEWAY_MIGRATIONS.len() as i64;
    if version > supported && stored_reader_floor(ctx)?.is_none_or(|floor| floor > supported) {
        return Err(GatewaySchemaVersionError::new(version, supported, "Gateway").into());
    }
    Ok(version)
}

/// An omob source build never moves the shared agent dir's store forward (omo#14382): every
/// released session on the device reads that store, and a schema only an unreleased build knows
/// would lock them out.
fn source_build_migration_refusal(
    ctx: &StoreContext,
    version: i64,
    env: &BTreeMap<String, String>,
    facts: &dyn PlatformFacts,
) -> Option<String> {
    if !is_dev_build_runtime(env) {
        return None;
    }
    let homes = account_homes(facts);
    let stores: [StoreLocator; 2] = [gateway_root_directory, gateway_database_path];
    let configured = Path::new(&ctx.config.agent_dir);
    let opened = std::fs::canonicalize(gateway_database_path(configured)).ok();
    let shared = is_shared_agent_dir(configured, homes.as_deref(), &stores)
        || opened.as_deref().is_some_and(|file| {
            is_shared_store_file(file, gateway_database_path, homes.as_deref())
        });
    if !shared {
        return None;
    }
    Some(format!(
        "a source build does not migrate a gateway store released sessions may share (the account's agent dir or its gateway store, or one whose account home cannot be read) from v{version} to v{}; run it with MAHO_CODING_AGENT_DIR set to an isolated agent dir",
        GATEWAY_MIGRATIONS.len()
    ))
}

fn write_reader_floor(ctx: &StoreContext, version: i64) -> Result<(), StoreError> {
    ctx.run(
        "INSERT INTO gateway_meta (key, value) VALUES (?, ?) ON CONFLICT (key) DO UPDATE SET value = excluded.value",
        &[
            v_str(GATEWAY_READER_FLOOR_KEY),
            v_str(gateway_reader_floor(version).to_string()),
        ],
    )?;
    Ok(())
}

/// Records this binary's reader floor on a store at exactly its schema that lacks it (one a binary from before the floor
/// migrated); a store already carrying it takes no write lock.
fn record_reader_floor(ctx: &StoreContext) -> Result<(), StoreError> {
    let supported = GATEWAY_MIGRATIONS.len() as i64;
    let floor = gateway_reader_floor(supported);
    let missing = || -> Result<bool, StoreError> {
        Ok(schema_version(ctx)? == supported && stored_reader_floor(ctx)? != Some(floor))
    };
    if !missing()? {
        return Ok(());
    }
    transaction(ctx, "migrate", || {
        if missing()? {
            write_reader_floor(ctx, supported)?;
        }
        Ok(())
    })
}

/// Applies pending migrations; a current store takes no write lock.
pub fn migrate(ctx: &StoreContext) -> Result<(), StoreError> {
    migrate_guarded(ctx, &process_env(), &SystemPlatformFacts)
}

pub fn migrate_guarded(
    ctx: &StoreContext,
    env: &BTreeMap<String, String>,
    facts: &dyn PlatformFacts,
) -> Result<(), StoreError> {
    let opened = schema_version(ctx)?;
    if opened < GATEWAY_MIGRATIONS.len() as i64
        && let Some(refusal) = source_build_migration_refusal(ctx, opened, env, facts)
    {
        return Err(StoreError::Migration(refusal));
    }
    loop {
        let version = schema_version(ctx)?;
        if version >= GATEWAY_MIGRATIONS.len() as i64 {
            return record_reader_floor(ctx);
        }
        // A CHECK-widening rebuild (v7 `bindings`, v15 `deliveries`) must run with foreign_keys OFF, which SQLite only
        // honors outside a transaction: a table drop would otherwise fire foreign-key actions from extension tables
        // referencing the rebuilt table. The pragma is restored to its prior value afterwards.
        let rebuilt = gateway_table_rebuild(version as usize);
        let mut prior_foreign_keys = 1;
        if rebuilt.is_some() {
            prior_foreign_keys = ctx
                .one("SELECT foreign_keys FROM pragma_foreign_keys", &[])?
                .as_ref()
                .map(|row| row_i64(row, "foreign_keys"))
                .unwrap_or(1);
            ctx.exec("PRAGMA foreign_keys = OFF")?;
        }
        let applied = transaction(ctx, "migrate", || {
            let current = schema_version(ctx)?;
            if current != version {
                return Ok(());
            }
            for statement in GATEWAY_MIGRATIONS[current as usize] {
                ctx.exec(statement)?;
            }
            if let Some(table) = rebuilt {
                let violations = ctx.all("SELECT parent FROM pragma_foreign_key_check", &[])?;
                if violations.iter().any(|row| row_str(row, "parent") == table) {
                    return Err(StoreError::Migration(format!(
                        "gateway schema {} would leave a foreign-key violation referencing {table}; staying at v{current}",
                        current + 1
                    )));
                }
            }
            ctx.exec(&format!("PRAGMA user_version = {}", current + 1))?;
            // The floor commits with the version it belongs to, so no reader ever sees a raised version with a stale
            // floor.
            write_reader_floor(ctx, current + 1)
        });
        if rebuilt.is_some() {
            ctx.exec(if prior_foreign_keys == 0 {
                "PRAGMA foreign_keys = OFF"
            } else {
                "PRAGMA foreign_keys = ON"
            })?;
        }
        applied?;
    }
}

pub(crate) fn refused(
    code: &str,
    message: impl Into<String>,
    details: Option<Value>,
) -> EnqueueOutcome {
    EnqueueOutcome::Refused {
        code: super::errors::ThreadErrorCode::parse(code)
            .unwrap_or_else(|| panic!("unknown thread error code: {code}")),
        message: message.into(),
        details,
    }
}

struct ReceiptRecord {
    args_hash: String,
    status: String,
    delivery_id: Option<String>,
    owner_instance: String,
    result: Option<String>,
}

fn select_receipt(
    ctx: &StoreContext,
    principal: &str,
    key: &str,
) -> Result<Option<ReceiptRecord>, StoreError> {
    let found = ctx.one(
        "SELECT args_hash, status, delivery_id, owner_instance, result FROM receipts WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ?",
        &[v_str(principal), v_str(key)],
    )?;
    Ok(found.map(|row| ReceiptRecord {
        args_hash: row_str(&row, "args_hash"),
        status: row_str(&row, "status"),
        delivery_id: row_opt_str(&row, "delivery_id"),
        owner_instance: row_str(&row, "owner_instance"),
        result: row_opt_str(&row, "result"),
    }))
}

/// How a retry under an existing delivery receipt is answered.
fn classify_receipt(
    ctx: &StoreContext,
    request: &EnqueueRequest,
    receipt: &ReceiptRecord,
) -> Result<EnqueueOutcome, StoreError> {
    if receipt.args_hash != request.receipt.args_hash {
        return Ok(refused(
            "idempotency_conflict",
            "The idempotency key was already used with different arguments.",
            None,
        ));
    }
    if receipt.status == "completed"
        && let Some(result) = &receipt.result
    {
        return Ok(EnqueueOutcome::Replay {
            result: serde_json::from_str(result).unwrap_or(Value::Null),
        });
    }
    let row = match &receipt.delivery_id {
        Some(delivery_id) => select_row(ctx, delivery_id)?,
        None => None,
    };
    let decided = row.as_ref().is_some_and(|row| {
        matches!(
            row.state,
            DeliveryState::Admitted | DeliveryState::Applied | DeliveryState::Refused
        )
    });
    if receipt.status == "prepared" && !decided && receipt.owner_instance == ctx.config.instance_id
    {
        return Ok(refused(
            "idempotency_in_progress",
            "The same delivery is already in progress.",
            None,
        ));
    }
    if receipt.status == "prepared"
        && decided
        && let Some(row) = row
    {
        let result = super::result::result_from_row(
            &row,
            queue_position(ctx, &row)?,
            request.endpoint_kind,
            true,
            false,
        );
        let result_value = serde_json::to_value(&result).unwrap_or(Value::Null);
        ctx.run(
            "UPDATE receipts SET status = 'completed', result = ?, updated_at = ? WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ?",
            &[v_str(result_value.to_string()), v_i64(request.now), v_str(&request.sender_principal), v_str(&request.receipt.idempotency_key)],
        )?;
        return Ok(EnqueueOutcome::Replay {
            result: result_value,
        });
    }
    if receipt.status == "prepared" {
        ctx.run(
            "UPDATE receipts SET status = 'uncertain', error_note = ?, updated_at = ? WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ?",
            &[
                v_str("the sender lost the acknowledgement before the target admitted the delivery"),
                v_i64(request.now),
                v_str(&request.sender_principal),
                v_str(&request.receipt.idempotency_key),
            ],
        )?;
    }
    Ok(refused(
        "idempotency_uncertain",
        "The earlier delivery may or may not reach the target; it is never sent twice.",
        Some(
            serde_json::json!({ "delivery_id": receipt.delivery_id, "state": row.map(|row| row.state.as_str()) }),
        ),
    ))
}

struct CausalPlacement {
    root_id: String,
    hop: i64,
    via: Vec<String>,
    new_root: bool,
}

fn place_causally(
    ctx: &StoreContext,
    request: &EnqueueRequest,
    inbound_hop: i64,
) -> Result<Result<CausalPlacement, EnqueueOutcome>, StoreError> {
    let placement = match &request.cause_delivery_id {
        Some(cause_id) => {
            // The engine names a consumed delivery by its ledger key, so a row taken in from another device is found
            // by that too (omo#13037).
            let cause = select_rows(
                ctx,
                "delivery_id = ? OR ledger_id = ?",
                &[v_str(cause_id), v_str(cause_id)],
                None,
            )?
            .into_iter()
            .next();
            let valid = cause.as_ref().is_some_and(|cause| {
                cause.target_durable_id == request.sender_node
                    && matches!(
                        cause.state,
                        DeliveryState::Admitting | DeliveryState::Admitted | DeliveryState::Applied
                    )
            });
            let Some(cause) = cause.filter(|_| valid) else {
                return Ok(Err(refused(
                    "invalid_arguments",
                    "The delivery this send continues is not one the sender received.",
                    Some(serde_json::json!({ "guard": "unknown_cause" })),
                )));
            };
            let mut via = cause.envelope.via.clone();
            via.push(request.sender_node.clone());
            CausalPlacement {
                root_id: cause.root_id.clone(),
                hop: cause.hop.max(inbound_hop) + 1,
                via,
                new_root: false,
            }
        }
        None => CausalPlacement {
            root_id: new_id("root"),
            hop: inbound_hop + 1,
            via: vec![request.sender_node.clone()],
            new_root: true,
        },
    };
    if let Some(claimed) = &request.claimed_root_id
        && *claimed != placement.root_id
    {
        return Ok(Err(refused(
            "invalid_arguments",
            "The causal root is derived by the gateway and cannot be chosen by the caller.",
            Some(serde_json::json!({ "guard": "forged_root" })),
        )));
    }
    if !placement.new_root {
        let root = ctx.one(
            "SELECT expires_at FROM causal_roots WHERE root_id = ?",
            &[v_str(&placement.root_id)],
        )?;
        if root
            .as_ref()
            .is_none_or(|root| row_i64(root, "expires_at") <= request.now)
        {
            return Ok(Err(refused(
                "loop_detected",
                "This causal chain is older than its lifetime.",
                Some(serde_json::json!({ "guard": "root_expired", "root_id": placement.root_id })),
            )));
        }
    }
    if request.target_durable_id == request.sender_node {
        return Ok(Err(refused(
            "loop_detected",
            "A session cannot deliver to itself through the gateway.",
            Some(serde_json::json!({ "guard": "self_send" })),
        )));
    }
    if placement.hop > MAX_HOPS {
        return Ok(Err(refused(
            "loop_detected",
            format!(
                "This delivery would be hop {}; at most {MAX_HOPS} are allowed.",
                placement.hop
            ),
            Some(serde_json::json!({ "guard": "hop_limit", "hop": placement.hop })),
        )));
    }
    let count = ctx
        .one(
            "SELECT COUNT(*) AS n FROM deliveries WHERE root_id = ? AND state != 'refused'",
            &[v_str(&placement.root_id)],
        )?
        .as_ref()
        .map(|row| row_i64(row, "n"))
        .unwrap_or(0);
    if count >= MAX_CAUSAL_DELIVERIES {
        return Ok(Err(refused(
            "loop_detected",
            format!("This causal chain already carried {count} deliveries."),
            Some(serde_json::json!({ "guard": "causal_budget", "root_id": placement.root_id })),
        )));
    }
    let edges: Vec<(String, String)> = ctx
        .all(
            "SELECT from_durable_id, to_durable_id FROM causal_edges WHERE root_id = ?",
            &[v_str(&placement.root_id)],
        )?
        .iter()
        .map(|row| {
            (
                row_str(row, "from_durable_id"),
                row_str(row, "to_durable_id"),
            )
        })
        .collect();
    if closes_cycle(&edges, &request.sender_node, &request.target_durable_id) {
        return Ok(Err(refused(
            "loop_detected",
            "The target already leads back to the sender in this causal chain.",
            Some(serde_json::json!({ "guard": "cycle", "root_id": placement.root_id })),
        )));
    }
    Ok(Ok(placement))
}

/// A send closes a cycle when the target already reaches the sender inside one causal chain.
pub fn closes_cycle(edges: &[(String, String)], from: &str, to: &str) -> bool {
    let mut seen: Vec<&str> = Vec::new();
    let mut stack: Vec<&str> = vec![to];
    while let Some(node) = stack.pop() {
        if node == from {
            return true;
        }
        if seen.contains(&node) {
            continue;
        }
        seen.push(node);
        for (edge_from, edge_to) in edges {
            if edge_from == node {
                stack.push(edge_to);
            }
        }
    }
    false
}

fn take_pair_token(
    ctx: &StoreContext,
    sender: &str,
    target_durable_id: &str,
    now: i64,
) -> Result<Option<EnqueueOutcome>, StoreError> {
    let bucket = ctx.one(
        "SELECT tokens, updated_at FROM rate_buckets WHERE sender = ? AND target_durable_id = ?",
        &[v_str(sender), v_str(target_durable_id)],
    )?;
    let tokens = match &bucket {
        None => PAIR_BUCKET_BURST,
        Some(bucket) => {
            let stored = bucket.get("tokens").and_then(Value::as_f64).unwrap_or(0.0);
            let updated = row_i64(bucket, "updated_at");
            PAIR_BUCKET_BURST.min(stored + ((now - updated).max(0) as f64) / PAIR_BUCKET_REFILL_MS)
        }
    };
    // An empty bucket means the sender spent at least the whole burst on this target within the time the bucket
    // takes to refill from empty: that is the burst the refusal reports, measured from the bucket it read.
    if tokens < 1.0 {
        let burst = PAIR_BUCKET_BURST as i64;
        let window_ms = (PAIR_BUCKET_BURST * PAIR_BUCKET_REFILL_MS) as i64;
        return Ok(Some(refused(
            "pair_loop_guard",
            pair_loop_guard_message(sender, target_durable_id, burst, window_ms),
            Some(serde_json::json!({
                "guard": "pair_loop",
                "burst": burst,
                "window_ms": window_ms,
                "retry_after_ms": ((1.0 - tokens) * PAIR_BUCKET_REFILL_MS).ceil() as i64,
            })),
        )));
    }
    ctx.run(
        "INSERT INTO rate_buckets (sender, target_durable_id, tokens, updated_at) VALUES (?, ?, ?, ?) ON CONFLICT(sender, target_durable_id) DO UPDATE SET tokens = excluded.tokens, updated_at = excluded.updated_at",
        &[v_str(sender), v_str(target_durable_id), SqliteValue::Real(tokens - 1.0), v_i64(now)],
    )?;
    Ok(None)
}

/// A minimal RFC 3339 reader: `YYYY-MM-DDTHH:MM:SS[.fff]Z`.
pub fn parse_rfc3339_millis(text: &str) -> Option<i64> {
    let (date, rest) = text.split_once('T')?;
    let mut date_parts = date.split('-');
    let year: i64 = date_parts.next()?.parse().ok()?;
    let month: i64 = date_parts.next()?.parse().ok()?;
    let day: i64 = date_parts.next()?.parse().ok()?;
    let rest = rest.trim_end_matches('Z');
    let (time, fraction) = rest.split_once('.').unwrap_or((rest, ""));
    let mut time_parts = time.split(':');
    let hour: i64 = time_parts.next()?.parse().ok()?;
    let minute: i64 = time_parts.next()?.parse().ok()?;
    let second: i64 = time_parts.next()?.parse().ok()?;
    let millis: i64 = if fraction.is_empty() {
        0
    } else {
        format!("{fraction:0<3}")[..3].parse().ok()?
    };
    Some(civil_to_millis(
        year, month, day, hour, minute, second, millis,
    ))
}

fn civil_to_millis(
    year: i64,
    month: i64,
    day: i64,
    hour: i64,
    minute: i64,
    second: i64,
    millis: i64,
) -> i64 {
    // Days from 1970-01-01 to the given civil date (Howard Hinnant's algorithm).
    let y = if month <= 2 { year - 1 } else { year };
    let era = if y >= 0 { y } else { y - 399 } / 400;
    let yoe = y - era * 400;
    let mp = (month + 9) % 12;
    let doy = (153 * mp + 2) / 5 + day - 1;
    let doe = yoe * 365 + yoe / 4 - yoe / 100 + doy;
    let days = era * 146_097 + doe - 719_468;
    ((days * 24 + hour) * 60 + minute) * 60_000 + second * 1_000 + millis
}

/// Formats `now` as an RFC 3339 UTC timestamp with milliseconds.
pub fn rfc3339(millis: i64) -> String {
    let total_seconds = millis.div_euclid(1_000);
    let ms = millis.rem_euclid(1_000);
    let days = total_seconds.div_euclid(86_400);
    let seconds_of_day = total_seconds.rem_euclid(86_400);
    let (year, month, day) = civil_from_days(days);
    let hour = seconds_of_day / 3_600;
    let minute = (seconds_of_day % 3_600) / 60;
    let second = seconds_of_day % 60;
    format!("{year:04}-{month:02}-{day:02}T{hour:02}:{minute:02}:{second:02}.{ms:03}Z")
}

fn civil_from_days(days: i64) -> (i64, i64, i64) {
    let z = days + 719_468;
    let era = if z >= 0 { z } else { z - 146_096 } / 146_097;
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1_460 + doe / 36_524 - doe / 146_096) / 365;
    let y = yoe + era * 400;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let d = doy - (153 * mp + 2) / 5 + 1;
    let m = if mp < 10 { mp + 3 } else { mp - 9 };
    (if m <= 2 { y + 1 } else { y }, m, d)
}

/// The sender half of a delivery.
pub fn enqueue(ctx: &StoreContext, request: &EnqueueRequest) -> Result<EnqueueOutcome, StoreError> {
    enqueue_with_hop(ctx, request, 0)
}

/// `enqueue` with the hops this device's record already carries: a delivery taken in from another device continues a
/// chain that began elsewhere, so its row starts that many hops in (omo#13037, `inbound_hop`).
fn enqueue_with_hop(
    ctx: &StoreContext,
    request: &EnqueueRequest,
    inbound_hop: i64,
) -> Result<EnqueueOutcome, StoreError> {
    let provenance = serde_json::to_value(&request.provenance).unwrap_or(Value::Null);
    if !is_provenance(&provenance) {
        return Ok(refused(
            "invalid_arguments",
            "Delivery provenance is required.",
            None,
        ));
    }
    if !is_durable_id(&request.target_durable_id) || !is_durable_id(&request.delivery_id) {
        return Ok(refused(
            "invalid_arguments",
            "The target session id is not a durable session id.",
            None,
        ));
    }
    let dead_claims = expired_dead_claims(ctx, &request.target_durable_id, request.now)?;
    if !begin_immediate(ctx, "enqueue", false)? {
        return Ok(EnqueueOutcome::Busy);
    }
    let mut marker: Option<std::path::PathBuf> = None;
    let mut committed = false;
    let commit_sql = if ctx.joining_transaction() {
        "RELEASE gateway_enqueue"
    } else {
        "COMMIT"
    };
    let outcome = (|| -> Result<EnqueueOutcome, StoreError> {
        let _ = delete_expired_receipt(
            ctx,
            &request.sender_principal,
            &request.receipt.idempotency_key,
            request.now,
        );
        if let Some(receipt) = select_receipt(
            ctx,
            &request.sender_principal,
            &request.receipt.idempotency_key,
        )? {
            let outcome = classify_receipt(ctx, request, &receipt)?;
            ctx.exec(commit_sql)?;
            committed = true;
            return Ok(outcome);
        }
        // Expired queued rows of this target are refused first, so neither a collapse nor the cap counts them
        // (omo#14466).
        let expired = refuse_expired_queued(
            ctx,
            request.now,
            RETENTION_SWEEP_BATCH,
            &request.target_durable_id,
        )?;
        let collapse = collapse_earlier(ctx, request)?;
        if let Some(absorbing) = collapse.absorbing {
            // The absorbed send keeps its own receipt, which the engine completes: a retry under its key replays
            // this answer.
            insert_prepared_receipt(ctx, request, &absorbing.delivery_id)?;
            let position = queue_position(ctx, &absorbing)?;
            ctx.exec(commit_sql)?;
            committed = true;
            for gone in &expired {
                unlink_marker(ctx, &gone.target_durable_id, &gone.delivery_id);
            }
            return Ok(EnqueueOutcome::Collapsed {
                row: Box::new(absorbing),
                queue_position: position,
            });
        }
        let bytes = request.body.len() as i64;
        if let Some(full) = backlog_refusal(
            ctx,
            &BacklogCheck {
                target: &request.target_durable_id,
                mode: request.mode,
                bytes,
                now: request.now,
                dead_claims: &dead_claims,
                target_running: request.endpoint_kind.is_some(),
            },
        )? {
            rollback_quietly(ctx);
            return Ok(full);
        }
        let placement = match place_causally(ctx, request, inbound_hop)? {
            Ok(placement) => placement,
            Err(refusal) => {
                rollback_quietly(ctx);
                return Ok(refusal);
            }
        };
        let sender = request
            .rate_principal
            .as_deref()
            .unwrap_or(&request.sender_principal);
        if let Some(budget) = take_pair_token(ctx, sender, &request.target_durable_id, request.now)?
        {
            rollback_quietly(ctx);
            return Ok(budget);
        }
        if placement.new_root {
            ctx.run(
                "INSERT INTO causal_roots (root_id, origin_principal, created_at, expires_at) VALUES (?, ?, ?, ?)",
                &[v_str(&placement.root_id), v_str(&request.sender_principal), v_i64(request.now), v_i64(request.now + ROOT_LIFETIME_MS)],
            )?;
        }
        ctx.run(
            "INSERT OR IGNORE INTO causal_edges (root_id, from_durable_id, to_durable_id, delivery_id, created_at) VALUES (?, ?, ?, ?, ?)",
            &[v_str(&placement.root_id), v_str(&request.sender_node), v_str(&request.target_durable_id), v_str(&request.delivery_id), v_i64(request.now)],
        )?;
        let row = DeliveryRow {
            delivery_id: request.delivery_id.clone(),
            target_durable_id: request.target_durable_id.clone(),
            seq: allocate_seq(ctx, &request.target_durable_id)?,
            sender: request.sender_principal.clone(),
            sender_turn: request.sender_turn.clone(),
            envelope: StoredDeliveryEnvelope {
                provenance: Some(request.provenance.clone()),
                origin: request.origin.clone(),
                actor: request.actor.clone(),
                via: placement.via.clone(),
                root_id: placement.root_id.clone(),
                hop: placement.hop,
                delivery_id: request.delivery_id.clone(),
                notice: request.notice.clone(),
            },
            body: request.body.clone(),
            bytes,
            mode_requested: request.mode,
            mode_effective: None,
            expected_turn_id: request.expected_turn_id,
            state: DeliveryState::Queued,
            reason: None,
            admitted_by: None,
            claimed_at: None,
            attempt: 0,
            admission_kind: None,
            wait_kind: None,
            turn_epoch: None,
            root_id: placement.root_id.clone(),
            hop: placement.hop,
            created_at: request.now,
            updated_at: request.now,
            expires_at: request.now.saturating_add(QUEUED_TTL_MS),
            ledger_id: None,
            verbatim_text: None,
            verbatim_display_text: None,
            collapse_key: request.collapse_key.clone(),
            // A follow-up is promised its own turn id at enqueue (FAP, #15871): the next id above every id the
            // session issued and every id already promised, in this transaction.
            reserved_turn_epoch: (request.mode == super::types::GatewayDeliveryMode::FollowUp)
                .then(|| {
                    crate::thread::turn_reservation::reserve_turn(ctx, &request.target_durable_id)
                })
                .transpose()?,
        };
        insert_delivery(ctx, &row)?;
        insert_prepared_receipt(ctx, request, &row.delivery_id)?;
        marker = Some(create_marker(
            ctx,
            &row.target_durable_id,
            &row.delivery_id,
            false,
        )?);
        let position = queue_position(ctx, &row)?;
        ctx.exec(commit_sql)?;
        committed = true;
        // The markers of rows this enqueue refused (expired, superseded) go only once those refusals committed: a
        // rolled-back enqueue leaves every queued row its wake.
        for gone in &expired {
            unlink_marker(ctx, &gone.target_durable_id, &gone.delivery_id);
        }
        for superseded in &collapse.superseded {
            unlink_marker(ctx, &request.target_durable_id, superseded);
        }
        Ok(EnqueueOutcome::Inserted {
            row: Box::new(row),
            queue_position: position,
        })
    })();
    if outcome.is_err() && !committed {
        rollback_quietly(ctx);
        if let Some(marker) = marker {
            let _ = std::fs::remove_file(marker);
        }
    }
    outcome
}

/// What a collapse key did to the sender's earlier undelivered deliveries under it (omo#14428).
struct Collapse {
    /// The earlier delivery the session's runtime already took: it absorbs this send.
    absorbing: Option<DeliveryRow>,
    /// The earlier deliveries still waiting in the gateway, refused `superseded`; their markers go once this send's
    /// transaction commits.
    superseded: Vec<String>,
}

/// A delivery under a collapse key replaces its sender's earlier undelivered one under that key (omo#14428, #14431): a
/// row still waiting in the gateway is refused `superseded` and its receipt replays that refusal; a row the session's
/// runtime already took absorbs the repeat (the runtime cannot give it back), so one key never leaves more than one
/// undelivered message.
fn collapse_earlier(ctx: &StoreContext, request: &EnqueueRequest) -> Result<Collapse, StoreError> {
    let Some(collapse_key) = &request.collapse_key else {
        return Ok(Collapse {
            absorbing: None,
            superseded: Vec::new(),
        });
    };
    let earlier = select_rows(
        ctx,
        &format!(
            "target_durable_id = ? AND sender = ? AND collapse_key = ? AND state IN {OPEN_STATES}"
        ),
        &[
            v_str(&request.target_durable_id),
            v_str(&request.sender_principal),
            v_str(collapse_key),
        ],
        Some("seq"),
    )?;
    if let Some(taken) = earlier
        .iter()
        .find(|row| row.state != DeliveryState::Queued)
    {
        return Ok(Collapse {
            absorbing: Some(taken.clone()),
            superseded: Vec::new(),
        });
    }
    for row in &earlier {
        transition(
            ctx,
            row,
            DeliveryState::Refused,
            request.now,
            Some(RefusalReason::Superseded),
        )?;
        // A retry of the superseded send replays its refusal, not the queued answer it got when it was sent.
        if let Some(refused_row) = select_row(ctx, &row.delivery_id)? {
            let result = super::result::result_from_row(&refused_row, 0, None, true, false);
            let result_value = serde_json::to_value(&result).unwrap_or(Value::Null);
            ctx.run(
                "UPDATE receipts SET status = 'completed', result = ?, updated_at = ? WHERE operation = 'deliver' AND delivery_id = ?",
                &[
                    v_str(result_value.to_string()),
                    v_i64(request.now),
                    v_str(&row.delivery_id),
                ],
            )?;
        }
    }
    Ok(Collapse {
        absorbing: None,
        superseded: earlier.into_iter().map(|row| row.delivery_id).collect(),
    })
}

/// The sender's delivery receipt, prepared: the engine completes it with the answer it reads back.
fn insert_prepared_receipt(
    ctx: &StoreContext,
    request: &EnqueueRequest,
    delivery_id: &str,
) -> Result<(), StoreError> {
    ctx.run(
        "INSERT INTO receipts (principal, operation, idempotency_key, args_hash, status, delivery_id, owner_instance, created_at, updated_at, expires_at) VALUES (?, 'deliver', ?, ?, 'prepared', ?, ?, ?, ?, ?)",
        &[
            v_str(&request.sender_principal),
            v_str(&request.receipt.idempotency_key),
            v_str(&request.receipt.args_hash),
            v_str(delivery_id),
            v_str(&ctx.config.instance_id),
            v_i64(request.now),
            v_i64(request.now),
            v_i64(request.now + GATEWAY_RECEIPT_RETENTION_MS),
        ],
    )?;
    Ok(())
}

fn delete_expired_receipt(
    ctx: &StoreContext,
    principal: &str,
    key: &str,
    now: i64,
) -> Result<usize, StoreError> {
    ctx.run(
        "DELETE FROM receipts WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ? AND expires_at <= ?",
        &[v_str(principal), v_str(key), v_i64(now)],
    )
}

pub(crate) fn claim_fingerprint(row: &DeliveryRow) -> String {
    let admitted = row
        .admitted_by
        .as_ref()
        .and_then(|identity| serde_json::to_string(identity).ok())
        .unwrap_or_else(|| "null".to_owned());
    format!("{admitted}#{}", row.attempt)
}

const CLEARED_CLAIM: &str = "admitted_by = NULL, claimed_at = NULL, mode_effective = NULL, admission_kind = NULL, wait_kind = NULL, turn_epoch = NULL";

fn transition(
    ctx: &StoreContext,
    row: &DeliveryRow,
    to: DeliveryState,
    now: i64,
    reason: Option<RefusalReason>,
) -> Result<(), StoreError> {
    if to == DeliveryState::Queued {
        ctx.run(&format!("UPDATE deliveries SET state = 'queued', {CLEARED_CLAIM}, updated_at = ? WHERE delivery_id = ?"), &[v_i64(now), v_str(&row.delivery_id)])?;
        return Ok(());
    }
    if to == DeliveryState::Refused {
        ctx.run("UPDATE deliveries SET state = 'refused', reason = ?, updated_at = ? WHERE delivery_id = ?", &[v_opt_str(reason.map(RefusalReason::as_str)), v_i64(now), v_str(&row.delivery_id)])?;
        return Ok(());
    }
    ctx.run(
        "UPDATE deliveries SET state = ?, updated_at = ? WHERE delivery_id = ?",
        &[v_str(to.as_str()), v_i64(now), v_str(&row.delivery_id)],
    )?;
    if to == DeliveryState::Applied {
        ctx.run(
            "UPDATE session_meta SET applied_seq = MAX(applied_seq, ?) WHERE durable_id = ?",
            &[v_i64(row.seq), v_str(&row.target_durable_id)],
        )?;
    }
    Ok(())
}

fn same_process(left: &ProcessIdentity, right: &ProcessIdentity) -> bool {
    left.instance_id == right.instance_id
        && left.pid == right.pid
        && left.process_start_time == right.process_start_time
}

/// Receiver barrier pass: claim verdicts are read before the lock, then applied under `BEGIN IMMEDIATE`
/// only to rows whose claim is still the one that was judged.
pub fn reconcile(
    ctx: &StoreContext,
    request: &ReconcileRequest,
) -> Result<ReconcileOutcome, StoreError> {
    let target = &request.target_durable_id;
    let rows = select_rows(
        ctx,
        "target_durable_id = ? AND state IN ('admitting', 'admitted')",
        &[v_str(target)],
        None,
    )?;
    let mut verdicts: BTreeMap<String, (String, DeliveryState)> = BTreeMap::new();
    for row in &rows {
        let Some(claimant) = &row.admitted_by else {
            continue;
        };
        if same_process(claimant, &request.self_identity) {
            continue;
        }
        // A claimant of another process is judged by its own transcript ledger, which this store
        // cannot read: an unproven claim is left alone (dual runtime), never re-queued blindly.
        let dead = claimant_is_dead(claimant);
        let to = if dead {
            DeliveryState::Queued
        } else {
            DeliveryState::Uncertain
        };
        verdicts.insert(row.delivery_id.clone(), (claim_fingerprint(row), to));
    }
    if ctx.config.test_hooks.announce_barrier {
        ctx.emit(GatewayStoreEvent::Barrier {
            op: "reconcile".to_owned(),
        });
    }
    transaction(ctx, "reconcile", || {
        let pending: Vec<&String> = request.ledger.pending.iter().collect();
        let emitted: Vec<&String> = request.ledger.emitted.iter().collect();
        let mut transitions = Vec::new();
        let mut dual = Vec::new();
        let open_rows = select_rows(
            ctx,
            &format!("target_durable_id = ? AND state IN {OPEN_STATES}"),
            &[v_str(target)],
            Some("seq"),
        )?;
        for row in &open_rows {
            let to;
            if row.state == DeliveryState::Queued {
                // A row taken in from another device that the session's ledger already wrote under its ledger key
                // reached the session live: it is settled applied, so the drain never admits it twice (omo#13037).
                let written = row
                    .ledger_id
                    .as_ref()
                    .is_some_and(|ledger_id| emitted.contains(&ledger_id));
                if written {
                    transition(ctx, row, DeliveryState::Applied, request.now, None)?;
                    transitions.push(DeliveryTransition {
                        delivery_id: row.delivery_id.clone(),
                        from: row.state,
                        to: DeliveryState::Applied,
                    });
                } else if row.expires_at <= request.now {
                    transition(
                        ctx,
                        row,
                        DeliveryState::Refused,
                        request.now,
                        Some(RefusalReason::Expired),
                    )?;
                    transitions.push(DeliveryTransition {
                        delivery_id: row.delivery_id.clone(),
                        from: row.state,
                        to: DeliveryState::Refused,
                    });
                }
                continue;
            }
            match &row.admitted_by {
                Some(claimant) if same_process(claimant, &request.self_identity) => {
                    let key = engine_key(row);
                    to = if emitted.iter().any(|id| id.as_str() == key) {
                        DeliveryState::Applied
                    } else if pending.iter().any(|id| id.as_str() == key) {
                        DeliveryState::Admitted
                    } else {
                        DeliveryState::Queued
                    };
                }
                None => to = DeliveryState::Queued,
                Some(_) => match verdicts.get(&row.delivery_id) {
                    Some((fingerprint, verdict))
                        if *fingerprint == claim_fingerprint(row)
                            && *verdict != DeliveryState::Uncertain =>
                    {
                        to = *verdict
                    }
                    _ => {
                        dual.push(row.delivery_id.clone());
                        continue;
                    }
                },
            }
            if to == row.state {
                continue;
            }
            transition(ctx, row, to, request.now, None)?;
            transitions.push(DeliveryTransition {
                delivery_id: row.delivery_id.clone(),
                from: row.state,
                to,
            });
        }
        // When no row transitioned, the open-state read already holds every queued row in seq order: reuse it
        // instead of running a second full select plus JSON parse. A transition may have changed states, so only
        // then read queued rows fresh.
        let queued: Vec<DeliveryRow> = if transitions.is_empty() {
            open_rows
                .iter()
                .filter(|row| row.state == DeliveryState::Queued)
                .cloned()
                .collect()
        } else {
            select_rows(
                ctx,
                "target_durable_id = ? AND state = 'queued'",
                &[v_str(target)],
                Some("seq"),
            )?
        };
        let markers = marker_names(ctx, target);
        if !markers.is_empty() {
            // A marker whose delivery is queued is the common case: test against the in-memory id set and only
            // fall back to a per-marker state query for stale or orphan marker files.
            let queued_ids: HashSet<&str> =
                queued.iter().map(|row| row.delivery_id.as_str()).collect();
            for name in markers {
                if queued_ids.contains(name.as_str()) {
                    continue;
                }
                let state = ctx
                    .one(
                        "SELECT state FROM deliveries WHERE delivery_id = ?",
                        &[v_str(&name)],
                    )?
                    .map(|row| row_str(&row, "state"));
                if state.as_deref() != Some("queued") {
                    unlink_marker(ctx, target, &name);
                }
            }
        }
        // The session's current turn id is recorded as issued, so no reservation names it (#15871). The upsert
        // already no-ops when the id does not rise, but the floor read skips the write entirely on an unchanged
        // reconcile pass.
        let issued = request.turn_epoch.unwrap_or(0);
        if issued > crate::thread::turn_reservation::turn_epoch_issued(ctx, target)? {
            ctx.run(
                crate::thread::turn_reservation::NOTE_TURN_ISSUED_SQL,
                &[v_str(target), v_str(target), v_i64(issued)],
            )?;
        }
        Ok(ReconcileOutcome {
            queued,
            transitions,
            dual_runtime: dual,
        })
    })
}

/// Whether another process's claim can be let go: its pid is gone, or its start time moved.
pub(crate) fn claimant_is_dead(claimant: &ProcessIdentity) -> bool {
    if claimant.pid <= 0 {
        return false;
    }
    let alive = Path::new(&format!("/proc/{}", claimant.pid)).exists();
    !alive
}

/// Rows of `target` past their lifetime that a runtime took and then died holding (omo#14466). No process can still
/// write them, so they do not count against the target's backlog; the target's own `reconcile` settles each one when
/// it runs again. Read before the write lock: the claim fingerprint lets the count notice a row reclaimed in between.
fn expired_dead_claims(
    ctx: &StoreContext,
    target: &str,
    now: i64,
) -> Result<BTreeMap<String, String>, StoreError> {
    let mut found = BTreeMap::new();
    for row in select_rows(
        ctx,
        "target_durable_id = ? AND state IN ('admitting', 'admitted') AND admitted_by IS NOT NULL AND expires_at <= ?",
        &[v_str(target), v_i64(now)],
        None,
    )? {
        if row.admitted_by.as_ref().is_some_and(claimant_is_dead) {
            found.insert(row.delivery_id.clone(), claim_fingerprint(&row));
        }
    }
    Ok(found)
}

/// A queued row past its lifetime that an enqueue refused `expired` without the target's drain (omo#14466).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ExpiredQueued {
    pub delivery_id: String,
    pub target_durable_id: String,
}

/// Settles `target`'s queued rows past their lifetime as `refused`/`expired`, at most `limit` of them, so a target
/// that stopped taking its queue frees its slots as its rows expire instead of answering `queue_full` until it runs
/// again. A row taken in from another device (`ledger_id` set) is left to the target's `reconcile`, which first checks
/// whether the same delivery already reached the session. Answers what it refused; the caller unlinks their inbox
/// markers once its transaction commits.
pub fn refuse_expired_queued(
    ctx: &StoreContext,
    now: i64,
    limit: i64,
    target: &str,
) -> Result<Vec<ExpiredQueued>, StoreError> {
    let expired: Vec<ExpiredQueued> = ctx
        .all(
            "SELECT delivery_id, target_durable_id FROM deliveries WHERE state = 'queued' AND ledger_id IS NULL AND expires_at <= ? AND target_durable_id = ? LIMIT ?",
            &[v_i64(now), v_str(target), v_i64(limit)],
        )?
        .iter()
        .map(|row| ExpiredQueued {
            delivery_id: row_str(row, "delivery_id"),
            target_durable_id: row_str(row, "target_durable_id"),
        })
        .collect();
    for row in &expired {
        ctx.run(
            "UPDATE deliveries SET state = 'refused', reason = 'expired', updated_at = ? WHERE delivery_id = ? AND state = 'queued'",
            &[v_i64(now), v_str(&row.delivery_id)],
        )?;
    }
    Ok(expired)
}

pub fn claim(ctx: &StoreContext, request: &ClaimRequest) -> Result<ClaimOutcome, StoreError> {
    transaction(ctx, "claim", || {
        let Some(row) = select_row(ctx, &request.delivery_id)? else {
            return Ok(ClaimOutcome::Lost {
                state: None,
                reason: None,
            });
        };
        if row.state != DeliveryState::Queued {
            return Ok(ClaimOutcome::Lost {
                state: Some(row.state),
                reason: None,
            });
        }
        // Registration and opening can both change after the pass's read. Check under the claim's write lock,
        // leaving the marker and attempt count untouched for the rightful receiver.
        if let Some(incarnation) = &request.incarnation {
            let owner = ctx.one(
                "SELECT incarnation, endpoint_socket FROM session_meta WHERE durable_id = ?",
                &[v_str(&row.target_durable_id)],
            )?;
            // Legacy discovery has no published incarnation. A cleared endpoint retains its incarnation.
            if let Some(owner) = &owner
                && let Some(owner_incarnation) = row_opt_str(owner, "incarnation")
                && (owner_incarnation != *incarnation
                    || row_opt_str(owner, "endpoint_socket").is_none())
            {
                return Ok(ClaimOutcome::Lost {
                    state: Some(row.state),
                    reason: None,
                });
            }
            if super::store_woken_ops::is_gated(ctx, &row.target_durable_id, request.now)? {
                return Ok(ClaimOutcome::Lost {
                    state: Some(row.state),
                    reason: Some(ClaimLostReason::Opening),
                });
            }
        }
        if row.expires_at <= request.now {
            transition(
                ctx,
                &row,
                DeliveryState::Refused,
                request.now,
                Some(RefusalReason::Expired),
            )?;
            unlink_marker(ctx, &row.target_durable_id, &row.delivery_id);
            return Ok(ClaimOutcome::Lost {
                state: Some(DeliveryState::Refused),
                reason: None,
            });
        }
        let claimed_by = serde_json::to_string(&request.self_identity).unwrap_or_default();
        ctx.run(
            "UPDATE deliveries SET state = 'admitting', admitted_by = ?, claimed_at = ?, attempt = attempt + 1, mode_effective = ?, updated_at = ? WHERE delivery_id = ? AND state = 'queued'",
            &[v_str(claimed_by), v_i64(request.now), v_str(request.lane.as_str()), v_i64(request.now), v_str(&request.delivery_id)],
        )?;
        unlink_marker(ctx, &row.target_durable_id, &row.delivery_id);
        match select_row(ctx, &request.delivery_id)? {
            Some(row) => Ok(ClaimOutcome::Claimed { row: Box::new(row) }),
            None => Ok(ClaimOutcome::Lost {
                state: None,
                reason: None,
            }),
        }
    })
}

pub fn record_outcome(
    ctx: &StoreContext,
    request: &RecordOutcomeRequest,
) -> Result<ClaimOutcome, StoreError> {
    transaction(ctx, "record_outcome", || {
        let Some(row) = select_row(ctx, &request.delivery_id)? else {
            return Ok(ClaimOutcome::Lost {
                state: None,
                reason: None,
            });
        };
        let owned = matches!(
            row.state,
            DeliveryState::Admitting | DeliveryState::Admitted
        ) && row
            .admitted_by
            .as_ref()
            .is_some_and(|claimant| same_process(claimant, &request.self_identity));
        if !owned {
            return Ok(ClaimOutcome::Lost {
                state: Some(row.state),
                reason: None,
            });
        }
        match &request.outcome {
            OutcomeRecord::Requeue => {
                transition(ctx, &row, DeliveryState::Queued, request.now, None)?
            }
            OutcomeRecord::Refused { reason } => transition(
                ctx,
                &row,
                DeliveryState::Refused,
                request.now,
                Some(*reason),
            )?,
            OutcomeRecord::Admitted {
                admission_kind,
                wait_kind,
                turn_epoch,
                mode_effective,
            }
            | OutcomeRecord::Applied {
                admission_kind,
                wait_kind,
                turn_epoch,
                mode_effective,
            } => {
                ctx.run(
                    "UPDATE deliveries SET admission_kind = ?, wait_kind = ?, turn_epoch = ?, mode_effective = COALESCE(?, mode_effective), updated_at = ? WHERE delivery_id = ?",
                    &[
                        v_str(admission_kind.clone()),
                        v_opt_str(wait_kind.as_deref()),
                        v_i64(*turn_epoch),
                        v_opt_str(mode_effective.map(EffectiveLane::as_str)),
                        v_i64(request.now),
                        v_str(&row.delivery_id),
                    ],
                )?;
                let to = if matches!(&request.outcome, OutcomeRecord::Applied { .. }) {
                    DeliveryState::Applied
                } else {
                    DeliveryState::Admitted
                };
                if row.state != to {
                    transition(ctx, &row, to, request.now, None)?;
                }
            }
        }
        match select_row(ctx, &request.delivery_id)? {
            Some(row) => Ok(ClaimOutcome::Claimed { row: Box::new(row) }),
            None => Ok(ClaimOutcome::Lost {
                state: None,
                reason: None,
            }),
        }
    })
}

pub fn refuse_queued(
    ctx: &StoreContext,
    now: i64,
    delivery_id: &str,
    reason: RefusalReason,
) -> Result<bool, StoreError> {
    transaction(ctx, "refuse", || {
        let Some(row) = select_row(ctx, delivery_id)? else {
            return Ok(false);
        };
        if row.state != DeliveryState::Queued {
            return Ok(false);
        }
        transition(ctx, &row, DeliveryState::Refused, now, Some(reason))?;
        unlink_marker(ctx, &row.target_durable_id, &row.delivery_id);
        Ok(true)
    })
}

/// omo#14313: a delivery the engine took in (`admitting`/`admitted`) and handed back unread when its session was
/// closed gracefully. The row is refused with `reason`, so its sender reads it as not delivered instead of admitted.
/// An `applied` row (the session read it) is never touched. Answers whether this call refused it.
pub fn refuse_returned(
    ctx: &StoreContext,
    now: i64,
    delivery_id: &str,
    reason: RefusalReason,
) -> Result<bool, StoreError> {
    transaction(ctx, "refuse_returned", || {
        let Some(row) = select_row(ctx, delivery_id)? else {
            return Ok(false);
        };
        if !matches!(
            row.state,
            DeliveryState::Admitting | DeliveryState::Admitted
        ) {
            return Ok(false);
        }
        transition(ctx, &row, DeliveryState::Refused, now, Some(reason))?;
        unlink_marker(ctx, &row.target_durable_id, &row.delivery_id);
        Ok(true)
    })
}

pub fn complete_receipt(
    ctx: &StoreContext,
    now: i64,
    principal: &str,
    idempotency_key: &str,
    result: &Value,
) -> Result<bool, StoreError> {
    transaction(ctx, "complete_receipt", || {
        let changed = ctx.run(
            "UPDATE receipts SET status = 'completed', result = ?, updated_at = ? WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ? AND status = 'prepared' AND owner_instance = ?",
            &[v_str(result.to_string()), v_i64(now), v_str(principal), v_str(idempotency_key), v_str(&ctx.config.instance_id)],
        )?;
        Ok(changed == 1)
    })
}

pub fn abandon_receipt(
    ctx: &StoreContext,
    now: i64,
    principal: &str,
    idempotency_key: &str,
    error_note: &str,
) -> Result<bool, StoreError> {
    transaction(ctx, "abandon_receipt", || {
        let changed = ctx.run(
            "UPDATE receipts SET status = 'uncertain', error_note = ?, updated_at = ? WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ? AND status = 'prepared' AND owner_instance = ?",
            &[v_str(error_note), v_i64(now), v_str(principal), v_str(idempotency_key), v_str(&ctx.config.instance_id)],
        )?;
        Ok(changed == 1)
    })
}

/// Takes in a record another device's service attested, for a session on this device that is not running (#13037 design
/// 5.5). Every refusal happens before the commit; an accepted record is the enqueue transaction's row, receipt and
/// inbox marker in one commit, its receipt completed with the answer so a repeat from the same device replays it.
///
/// The receipt is keyed by the attested device alone, like the ledger id, so the session a record claims cannot turn a
/// repeated delivery id into a second delivery. A repeat whose receipt expired but whose row is still stored answers from
/// that row (`answer_from_ledger_row`), which is what the receipt's argument hash would have answered.
pub fn intake(ctx: &StoreContext, request: &IntakeRequest) -> Result<IntakeOutcome, StoreError> {
    let record = &request.record;
    let device = &request.attested_device;
    if !is_durable_id(device)
        || !is_durable_id(&record.delivery_id)
        || !is_durable_id(&record.session_id)
        || !(1..=i64::MAX).contains(&record.chain_count)
        || request
            .notice
            .as_deref()
            .is_some_and(|notice| !is_durable_id(notice))
    {
        return Ok(intake_refused(
            "invalid_arguments",
            "The intake record is malformed.",
            None,
        ));
    }
    let sender_session = (record.sender.kind == "agent")
        .then_some(record.sender.session_id.as_deref())
        .flatten();
    let Some(sender_session) = sender_session.filter(|session| is_durable_id(session)) else {
        return Ok(intake_refused(
            "unsupported",
            "Only an agent sender can reach a session that is not running.",
            Some(serde_json::json!({ "reason": "sender_not_allowed" })),
        ));
    };
    if record.deliver_as != "followUp" {
        return Ok(intake_refused(
            "turn_conflict",
            "A session that is not running has no turn to steer.",
            Some(serde_json::json!({ "target": record.session_id })),
        ));
    }
    if request.target_session_kind != "interactive" {
        return Ok(intake_refused(
            "not_resumable",
            "A child or worker session is not started for a delivery.",
            Some(serde_json::json!({ "reason": "not_wakeable" })),
        ));
    }
    if let Some(limit) = request.chain_count_limit
        && record.chain_count > limit
    {
        return Ok(intake_refused(
            "unsupported",
            "The delivery's chain is over this machine's chain limit.",
            Some(serde_json::json!({
                "reason": "chain_count_limit",
                "chain_count": record.chain_count,
                "limit": limit,
            })),
        ));
    }
    let ledger_id = format!("device:{device}/{}", record.delivery_id);
    let principal = format!("device:{device}");
    let actor = record
        .sender
        .name
        .as_deref()
        .map(str::trim)
        .filter(|name| !name.is_empty())
        .unwrap_or(sender_session)
        .to_owned();
    let enqueue_request = EnqueueRequest {
        provenance: request.provenance.clone(),
        now: request.now,
        delivery_id: new_id("delivery"),
        target_durable_id: record.session_id.clone(),
        sender_principal: principal.clone(),
        rate_principal: Some(principal.clone()),
        sender_node: format!("{principal}#session:{sender_session}"),
        sender_turn: None,
        cause_delivery_id: None,
        claimed_root_id: None,
        origin: EnvelopeOrigin::Session {
            session: sender_session.to_owned(),
        },
        actor,
        body: record.text.clone(),
        mode: GatewayDeliveryMode::FollowUp,
        expected_turn_id: None,
        receipt: ReceiptRef {
            idempotency_key: record.delivery_id.clone(),
            args_hash: hash_args(&serde_json::json!({
                "target": record.session_id,
                "text": record.text,
                "display_text": record.display_text,
                "deliver_as": record.deliver_as,
                "chain_count": record.chain_count,
            })),
        },
        endpoint_kind: None,
        collapse_key: None,
        notice: request.notice.clone(),
    };
    // A repeat whose receipt expired but whose row is still stored answers from that row: the receipt's argument hash
    // would have answered the same, so the ledger key alone decides it.
    if let Some(row) = ledger_row(ctx, &ledger_id)? {
        return answer_from_ledger_row(ctx, &row, record, &ledger_id);
    }
    // The ledger row is looked up above, in the same snapshot, so the unique index is never met here; if another writer
    // raced it, intake still answers from the row rather than let the raw constraint error out.
    let outcome = match enqueue_with_hop(ctx, &enqueue_request, record.chain_count - 1) {
        Ok(outcome) => outcome,
        Err(StoreError::Sql(error)) if is_ledger_conflict(&error) => {
            return match ledger_row(ctx, &ledger_id)? {
                Some(row) => answer_from_ledger_row(ctx, &row, record, &ledger_id),
                None => Err(StoreError::Sql(error)),
            };
        }
        Err(error) => return Err(error),
    };
    match outcome {
        EnqueueOutcome::Inserted {
            row,
            queue_position,
        }
        | EnqueueOutcome::Collapsed {
            row,
            queue_position,
        } => {
            let answer = intake_answer(record, &row, &ledger_id, queue_position);
            mark_intake(
                ctx,
                request.now,
                &IntakeMark {
                    principal: principal.as_str(),
                    idempotency_key: record.delivery_id.as_str(),
                    delivery_id: row.delivery_id.as_str(),
                    ledger_id: ledger_id.as_str(),
                    record,
                    answer: &answer,
                },
            )?;
            Ok(IntakeOutcome::Queued {
                delivery_id: record.delivery_id.clone(),
                row_id: row.delivery_id.clone(),
                ledger_id,
                queue_position,
                deduplicated: false,
            })
        }
        EnqueueOutcome::Replay { result } => {
            let parsed = serde_json::from_value::<IntakeOutcome>(result.clone()).unwrap_or(
                IntakeOutcome::Refused {
                    code: super::errors::ThreadErrorCode::parse("internal_error")
                        .expect("a known code"),
                    message: "The intake receipt held no answer.".to_owned(),
                    details: None,
                },
            );
            Ok(match parsed {
                IntakeOutcome::Queued {
                    delivery_id,
                    row_id,
                    ledger_id,
                    queue_position,
                    ..
                } => IntakeOutcome::Queued {
                    delivery_id,
                    row_id,
                    ledger_id,
                    queue_position,
                    deduplicated: true,
                },
                other => other,
            })
        }
        EnqueueOutcome::Refused {
            code,
            message,
            details,
        } => {
            // A prepared receipt of this key means an earlier intake committed its row and then stopped before it marked
            // it: the row is this record's, so it is marked now and the repeat answers as the first one would.
            if details.as_ref().is_none_or(Value::is_null)
                && code.as_str() == "idempotency_in_progress"
                && let Some(delivery_id) =
                    receipt_delivery_id(ctx, &principal, &record.delivery_id)?
                && let Some(row) = select_row(ctx, &delivery_id)?
            {
                let position = queue_position(ctx, &row)?;
                let answer = intake_answer(record, &row, &ledger_id, position);
                mark_intake(
                    ctx,
                    request.now,
                    &IntakeMark {
                        principal: principal.as_str(),
                        idempotency_key: record.delivery_id.as_str(),
                        delivery_id: row.delivery_id.as_str(),
                        ledger_id: ledger_id.as_str(),
                        record,
                        answer: &answer,
                    },
                )?;
                return Ok(IntakeOutcome::Queued {
                    delivery_id: record.delivery_id.clone(),
                    row_id: row.delivery_id.clone(),
                    ledger_id,
                    queue_position: position,
                    deduplicated: true,
                });
            }
            Ok(IntakeOutcome::Refused {
                code,
                message,
                details,
            })
        }
        EnqueueOutcome::Busy => Ok(IntakeOutcome::Busy),
    }
}

/// The row an earlier intake stored under this ledger key, if it is still there.
fn ledger_row(ctx: &StoreContext, ledger_id: &str) -> Result<Option<DeliveryRow>, StoreError> {
    Ok(
        select_rows(ctx, "ledger_id = ?", &[v_str(ledger_id)], None)?
            .into_iter()
            .next(),
    )
}

fn is_ledger_conflict(error: &rusqlite::Error) -> bool {
    let rusqlite::Error::SqliteFailure(failure, message) = error else {
        return false;
    };
    failure.code == rusqlite::ErrorCode::ConstraintViolation
        && message
            .as_deref()
            .is_some_and(|message| message.contains("deliveries.ledger_id"))
}

fn receipt_delivery_id(
    ctx: &StoreContext,
    principal: &str,
    idempotency_key: &str,
) -> Result<Option<String>, StoreError> {
    let found = ctx.one(
        "SELECT delivery_id FROM receipts WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ?",
        &[v_str(principal), v_str(idempotency_key)],
    )?;
    Ok(found
        .as_ref()
        .map(|row| row_str(row, "delivery_id"))
        .filter(|delivery_id| !delivery_id.is_empty()))
}

/// A repeat of a delivery whose row is still stored after its receipt expired: answered from that row as the first
/// answer was, with `deduplicated` set, when it carries what the row holds; any other content is an
/// `idempotency_conflict`, as the receipt's argument hash would have answered.
fn answer_from_ledger_row(
    ctx: &StoreContext,
    row: &DeliveryRow,
    record: &IntakeRecord,
    ledger_id: &str,
) -> Result<IntakeOutcome, StoreError> {
    let same = row.target_durable_id == record.session_id
        && row.verbatim_text.as_deref() == Some(record.text.as_str())
        && row.verbatim_display_text.as_deref() == Some(record.display_text.as_str())
        && row.hop == record.chain_count
        && row.envelope.origin.session_id()
            == (record.sender.kind == "agent")
                .then_some(record.sender.session_id.as_deref())
                .flatten();
    if !same {
        return Ok(intake_refused(
            "idempotency_conflict",
            "This delivery id was already taken in with other content.",
            Some(serde_json::json!({ "ledger_id": ledger_id })),
        ));
    }
    Ok(IntakeOutcome::Queued {
        delivery_id: record.delivery_id.clone(),
        row_id: row.delivery_id.clone(),
        ledger_id: ledger_id.to_owned(),
        queue_position: queue_position(ctx, row)?,
        deduplicated: true,
    })
}

/// Marks the row this intake stored with its ledger key and verbatim text, and completes the receipt with the answer in
/// the same commit, so a repeat from the same device replays it.
struct IntakeMark<'a> {
    principal: &'a str,
    idempotency_key: &'a str,
    delivery_id: &'a str,
    ledger_id: &'a str,
    record: &'a IntakeRecord,
    answer: &'a Value,
}

fn mark_intake(ctx: &StoreContext, now: i64, mark: &IntakeMark<'_>) -> Result<(), StoreError> {
    transaction(ctx, "intake_mark", || {
        ctx.run(
            "UPDATE deliveries SET ledger_id = ?, verbatim_text = ?, verbatim_display_text = ?, updated_at = ? WHERE delivery_id = ?",
            &[
                v_str(mark.ledger_id),
                v_str(&mark.record.text),
                v_str(&mark.record.display_text),
                v_i64(now),
                v_str(mark.delivery_id),
            ],
        )?;
        ctx.run(
            "UPDATE receipts SET status = 'completed', result = ?, updated_at = ? WHERE principal = ? AND operation = 'deliver' AND idempotency_key = ? AND status = 'prepared' AND owner_instance = ?",
            &[
                v_str(mark.answer.to_string()),
                v_i64(now),
                v_str(mark.principal),
                v_str(mark.idempotency_key),
                v_str(&ctx.config.instance_id),
            ],
        )?;
        Ok(())
    })
}

fn intake_answer(
    record: &IntakeRecord,
    row: &DeliveryRow,
    ledger_id: &str,
    queue_position: i64,
) -> Value {
    serde_json::json!({
        "kind": "queued",
        "delivery_id": record.delivery_id,
        "row_id": row.delivery_id,
        "ledger_id": ledger_id,
        "queue_position": queue_position,
        "deduplicated": false,
    })
}

fn intake_refused(code: &str, message: &str, details: Option<Value>) -> IntakeOutcome {
    IntakeOutcome::Refused {
        code: super::errors::ThreadErrorCode::parse(code)
            .unwrap_or_else(|| panic!("unknown thread error code: {code}")),
        message: message.to_owned(),
        details,
    }
}

/// What a retained delivery receipt reports of its row, as application evidence (omo#14623). A queued row needs the
/// write lock to expire it: one past its lifetime that no claim ever touched is settled `expired` here. An unresolved
/// claim never expires by time alone.
fn current_receipt_outcome(
    ctx: &StoreContext,
    row: &DeliveryRow,
    now: i64,
) -> Result<ReceiptOutcome, StoreError> {
    Ok(match row.state {
        DeliveryState::Applied => ReceiptOutcome::Applied,
        DeliveryState::Admitted => ReceiptOutcome::Admitted,
        DeliveryState::Admitting | DeliveryState::Uncertain => ReceiptOutcome::OutcomeUnavailable,
        DeliveryState::Refused => {
            match row.reason.as_deref().and_then(ReceiptRefusalReason::parse) {
                Some(reason) => ReceiptOutcome::Refused { reason },
                None => ReceiptOutcome::OutcomeUnavailable,
            }
        }
        DeliveryState::Queued => {
            if row.expires_at > now {
                ReceiptOutcome::Pending
            } else if row.attempt != 0 || row.admitted_by.is_some() {
                // A local message cannot reach an engine without a claim. If a previous claim existed, only
                // reconciliation with its application evidence can establish non-delivery.
                ReceiptOutcome::OutcomeUnavailable
            } else {
                transition(
                    ctx,
                    row,
                    DeliveryState::Refused,
                    now,
                    Some(RefusalReason::Expired),
                )?;
                unlink_marker(ctx, &row.target_durable_id, &row.delivery_id);
                ReceiptOutcome::Refused {
                    reason: ReceiptRefusalReason::Expired,
                }
            }
        }
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReceiptOutcomeRequest {
    pub now: i64,
    /// Authenticated principal, never the session claimed in a relayed message body.
    pub principal: String,
    pub delivery_id: String,
    pub target_durable_id: String,
    /// Receiver-owned path resolved by the local consumer; never a wire field.
    pub session_path: Option<String>,
}

/// Whether the session file holds the custom message the engine wrote for `delivery_id` (`sessionHasToken`).
fn session_has_token(
    session_path: Option<&str>,
    delivery_id: &str,
) -> Result<bool, std::io::Error> {
    let Some(path) = session_path else {
        return Ok(false);
    };
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => return Err(error),
    };
    let text = String::from_utf8_lossy(&bytes);
    Ok(text
        .lines()
        .filter(|line| line.contains(delivery_id))
        .any(|line| {
            serde_json::from_str::<Value>(line).is_ok_and(|entry| {
                entry["type"] == "custom_message"
                    && entry["customType"] == SESSION_CONTROL_DELIVERY_TYPE
                    && entry["details"]["delivery_id"] == delivery_id
            })
        }))
}

/// Bounded refusal-only candidates. A claim (`claim_refusal_notice`), after authorization, owns each notice once.
pub fn refusal_notices(ctx: &StoreContext, now: i64) -> Result<Vec<RefusalNotice>, StoreError> {
    let sql = format!(
        "SELECT {} FROM deliveries WHERE state = 'refused' AND reason IN ('expired', 'not_steerable', 'turn_conflict', 'target_closed') AND ledger_id IS NOT NULL AND updated_at > ? AND NOT EXISTS (SELECT 1 FROM receipts r WHERE r.operation = 'outcome_notice' AND r.delivery_id = deliveries.delivery_id) ORDER BY updated_at LIMIT 32",
        DELIVERY_COLUMNS.join(", ")
    );
    let mut notices = Vec::new();
    for record in ctx.all(&sql, &[v_i64(now - GATEWAY_RECEIPT_RETENTION_MS)])? {
        let row = row_from_record(&record);
        let ReceiptOutcome::Refused { reason } = current_receipt_outcome(ctx, &row, now)? else {
            continue;
        };
        let Some(device) = row.sender.strip_prefix("device:") else {
            continue;
        };
        let super::types::EnvelopeOrigin::Session { session } = &row.envelope.origin else {
            continue;
        };
        let prefix = format!("{}/", row.sender);
        let Some(delivery_id) = row
            .ledger_id
            .as_deref()
            .and_then(|ledger| ledger.strip_prefix(prefix.as_str()))
        else {
            continue;
        };
        notices.push(RefusalNotice {
            row_id: row.delivery_id.clone(),
            delivery_id: delivery_id.to_owned(),
            device: device.to_owned(),
            session: session.clone(),
            target_durable_id: row.target_durable_id.clone(),
            reason,
        });
    }
    Ok(notices)
}

/// Uses the existing durable pair bucket and receipt retention; a lost notice is repaired by query.
pub fn claim_refusal_notice(
    ctx: &StoreContext,
    now: i64,
    notice: &RefusalNotice,
    suppress: bool,
) -> Result<bool, StoreError> {
    transaction(ctx, "claim_outcome_notice", || {
        let Some(row) = select_row(ctx, &notice.row_id)? else {
            return Ok(false);
        };
        let expected_sender = format!("device:{}", notice.device);
        let expected_ledger = format!("device:{}/{}", notice.device, notice.delivery_id);
        if row.state != DeliveryState::Refused
            || row.reason.as_deref() != Some(notice.reason.as_str())
            || row.sender != expected_sender
            || row.ledger_id.as_deref() != Some(expected_ledger.as_str())
            || row.target_durable_id != notice.target_durable_id
            || row.envelope.origin.session_id() != Some(notice.session.as_str())
        {
            return Ok(false);
        }
        let key = format!("outcome-notice:{}", notice.device);
        let held = ctx.one(
            "SELECT delivery_id FROM receipts WHERE principal = ? AND operation = 'outcome_notice' AND idempotency_key = ?",
            &[v_str(&key), v_str(&notice.row_id)],
        )?;
        if held.is_some() {
            return Ok(false);
        }
        if !suppress && take_pair_token(ctx, "outcome-notice", &notice.device, now)?.is_some() {
            return Ok(false);
        }
        ctx.run(
            "INSERT INTO receipts (principal, operation, idempotency_key, args_hash, status, delivery_id, owner_instance, created_at, updated_at, expires_at) VALUES (?, 'outcome_notice', ?, ?, 'completed', ?, ?, ?, ?, ?)",
            &[
                v_str(&key),
                v_str(&notice.row_id),
                v_str(notice.reason.as_str()),
                v_str(&notice.row_id),
                v_str(&ctx.config.instance_id),
                v_i64(now),
                v_i64(now),
                v_i64(now + GATEWAY_RECEIPT_RETENTION_MS),
            ],
        )?;
        Ok(true)
    })
}

/// A read can reconcile a pending delivery and refresh an existing session receipt. It never creates a delivery.
pub fn receipt_outcome(
    ctx: &StoreContext,
    request: &ReceiptOutcomeRequest,
) -> Result<ReceiptOutcome, StoreError> {
    let key = if request.principal.starts_with("device:") {
        format!("{}/{}", request.principal, request.delivery_id)
    } else {
        request.delivery_id.clone()
    };
    let find = || -> Result<Option<DeliveryRow>, StoreError> {
        Ok(select_rows(
            ctx,
            "sender = ? AND target_durable_id = ? AND (delivery_id = ? OR ledger_id = ?)",
            &[
                v_str(&request.principal),
                v_str(&request.target_durable_id),
                v_str(&key),
                v_str(&key),
            ],
            None,
        )?
        .into_iter()
        .next())
    };
    let Some(before) = find()? else {
        // A live RPC admission bypasses intake. Its engine-stamped, device-scoped transcript ID is still
        // authoritative application evidence; absence proves neither expiry nor admission.
        if request.principal.starts_with("device:")
            && let Some(path) = request.session_path.as_deref()
        {
            return Ok(match session_has_token(Some(path), &key) {
                Ok(true) => ReceiptOutcome::Applied,
                Ok(false) | Err(_) => ReceiptOutcome::OutcomeUnavailable,
            });
        }
        return Ok(ReceiptOutcome::OutcomeUnavailable);
    };
    let session = request.principal.starts_with("session:");
    let remember = |row: &DeliveryRow,
                    outcome: ReceiptOutcome|
     -> Result<ReceiptOutcome, StoreError> {
        if !session {
            return Ok(outcome);
        }
        let encoded = serde_json::to_string(&outcome).unwrap_or_default();
        ctx.run(
            "UPDATE receipts SET result = json_set(result, '$.outcome', json(?)), updated_at = ? WHERE principal = ? AND operation = 'deliver' AND delivery_id = ? AND status = 'completed' AND expires_at > ? AND json_extract(result, '$.kind') = 'ok' AND COALESCE(json_extract(result, '$.outcome'), '') != ?",
            &[
                v_str(&encoded),
                v_i64(request.now),
                v_str(&request.principal),
                v_str(&row.delivery_id),
                v_i64(request.now),
                v_str(&encoded),
            ],
        )?;
        Ok(outcome)
    };
    // Terminal facts are immutable. Only a session needs the writer to refresh its saved receipt.
    if matches!(
        before.state,
        DeliveryState::Applied | DeliveryState::Refused
    ) {
        if !session {
            return current_receipt_outcome(ctx, &before, request.now);
        }
        return transaction(ctx, "receipt_outcome", || {
            let Some(row) = find()? else {
                return Ok(ReceiptOutcome::OutcomeUnavailable);
            };
            let outcome = current_receipt_outcome(ctx, &row, request.now)?;
            remember(&row, outcome)
        });
    }
    let paths: Vec<String> = match request.session_path.as_deref() {
        Some(path) => vec![path.to_owned()],
        None => find_disk_sessions(
            &Path::new(&ctx.config.agent_dir).join("sessions"),
            &before.target_durable_id,
            true,
            &[],
        )
        .into_iter()
        .filter(|session| session.durable_id == before.target_durable_id)
        .map(|session| session.session_path)
        .collect(),
    };
    let mut written = false;
    if let [path] = paths.as_slice() {
        match session_has_token(Some(path.as_str()), engine_key(&before)) {
            Ok(found) => written = found,
            Err(_) => return Ok(ReceiptOutcome::OutcomeUnavailable),
        }
    }
    transaction(ctx, "receipt_outcome", || {
        let Some(row) = find()? else {
            return Ok(ReceiptOutcome::OutcomeUnavailable);
        };
        if matches!(row.state, DeliveryState::Applied | DeliveryState::Refused) {
            let outcome = current_receipt_outcome(ctx, &row, request.now)?;
            return remember(&row, outcome);
        }
        if row.state != before.state || claim_fingerprint(&row) != claim_fingerprint(&before) {
            return Ok(ReceiptOutcome::OutcomeUnavailable);
        }
        if written {
            transition(ctx, &row, DeliveryState::Applied, request.now, None)?;
            unlink_marker(ctx, &row.target_durable_id, &row.delivery_id);
            return remember(&row, ReceiptOutcome::Applied);
        }
        let outcome = current_receipt_outcome(ctx, &row, request.now)?;
        remember(&row, outcome)
    })
}

#[derive(Debug, Clone, PartialEq, serde::Serialize, serde::Deserialize)]
pub struct DeliveryView {
    pub row: DeliveryRow,
    pub queue_position: i64,
}

pub fn delivery_view(
    ctx: &StoreContext,
    delivery_id: &str,
) -> Result<Option<DeliveryView>, StoreError> {
    match select_row(ctx, delivery_id)? {
        Some(row) => {
            let position = queue_position(ctx, &row)?;
            Ok(Some(DeliveryView {
                row,
                queue_position: position,
            }))
        }
        None => Ok(None),
    }
}

pub fn list_deliveries(
    ctx: &StoreContext,
    target_durable_id: Option<&str>,
    root_id: Option<&str>,
    states: Option<&[DeliveryState]>,
) -> Result<Vec<DeliveryRow>, StoreError> {
    // An explicit empty state list matches no row; do not run the query at all.
    if let Some(states) = states
        && states.is_empty()
    {
        return Ok(Vec::new());
    }
    let state_clause = match states {
        None => String::new(),
        Some([_]) => " AND state = ?".to_owned(),
        Some(many) => {
            let placeholders = many.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            format!(" AND state IN ({placeholders})")
        }
    };
    let state_params: Vec<SqliteValue> = states
        .unwrap_or(&[])
        .iter()
        .map(|state| v_str(state.as_str()))
        .collect();
    if let Some(target) = target_durable_id {
        let mut params = vec![v_str(target)];
        params.extend(state_params);
        // For a multi-state IN filter, `+seq` keeps SQLite off UNIQUE(target_durable_id, seq) (which would only
        // avoid the tiny sort by scanning many historical rows) and drives the lookup through
        // deliveries_target_state_seq(target_durable_id, state, seq).
        let order = if states.is_some_and(|states| states.len() > 1) {
            "+seq"
        } else {
            "seq"
        };
        return select_rows(
            ctx,
            &format!("target_durable_id = ?{state_clause}"),
            &params,
            Some(order),
        );
    }
    if let Some(root) = root_id {
        let mut params = vec![v_str(root)];
        params.extend(state_params);
        return select_rows(
            ctx,
            &format!("root_id = ?{state_clause}"),
            &params,
            Some("created_at, seq"),
        );
    }
    if let Some(states) = states {
        let clause = if states.len() == 1 {
            "state = ?".to_owned()
        } else {
            let placeholders = states.iter().map(|_| "?").collect::<Vec<_>>().join(", ");
            format!("state IN ({placeholders})")
        };
        return select_rows(ctx, &clause, &state_params, Some("created_at, seq"));
    }
    select_rows(ctx, "1 = 1", &[], Some("created_at, seq"))
}

pub fn is_referenced(ctx: &StoreContext, durable_id: &str) -> Result<bool, StoreError> {
    let open = ctx
        .one(&format!("SELECT COUNT(*) AS n FROM deliveries WHERE target_durable_id = ? AND state IN {OPEN_STATES}"), &[v_str(durable_id)])?
        .as_ref()
        .map(|row| row_i64(row, "n"))
        .unwrap_or(0);
    if open > 0 {
        return Ok(true);
    }
    Ok(!marker_names(ctx, durable_id).is_empty())
}

pub fn journal_mode(ctx: &StoreContext) -> Result<String, StoreError> {
    Ok(ctx
        .one("SELECT journal_mode FROM pragma_journal_mode()", &[])?
        .as_ref()
        .map(|row| row_str(row, "journal_mode"))
        .unwrap_or_default())
}

/// Opens a store connection with the pragmas every gateway store runs with.
pub fn open_connection(path: &Path, busy_timeout_ms: u64) -> Result<Connection, StoreError> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).map_err(|error| StoreError::Message(error.to_string()))?;
    }
    let conn = Connection::open(path)?;
    conn.busy_timeout(Duration::from_millis(busy_timeout_ms))?;
    conn.execute_batch("PRAGMA journal_mode = WAL; PRAGMA foreign_keys = ON")?;
    Ok(conn)
}

#[cfg(test)]
impl StoreContext {
    pub fn test_config() -> GatewayStoreConfig {
        GatewayStoreConfig {
            agent_dir: std::env::temp_dir()
                .join("maho-gateway-test")
                .to_string_lossy()
                .into_owned(),
            busy_timeout_ms: 50,
            lock_wait_max_ms: 500,
            instance_id: "test-instance".to_owned(),
            runtime_instance: None,
            legacy_mailbox_directories: Vec::new(),
            test_hooks: Default::default(),
        }
    }

    pub fn test_identity() -> ProcessIdentity {
        ProcessIdentity {
            pid: std::process::id() as i64,
            process_start_time: None,
            instance_id: "test-instance".to_owned(),
            runtime_instance: None,
        }
    }
}

/// The claiming process's start time, so a later claim of the same pid is recognised as another process.
pub fn self_identity_now() -> Option<String> {
    let stat = std::fs::read_to_string("/proc/self/stat").ok()?;
    let rest = stat.rsplit_once(')')?.1.trim();
    rest.split_whitespace().nth(19).map(str::to_owned)
}

/// A record a caller reads back without the delivery machinery.
pub fn json_string(value: &Value) -> String {
    json_value(value).to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rfc3339_round_trips() {
        let millis = 1_767_225_600_123;
        assert_eq!(parse_rfc3339_millis(&rfc3339(millis)), Some(millis));
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00.000Z");
    }

    #[test]
    fn a_cycle_is_closed_when_the_target_reaches_the_sender() {
        let edges = vec![
            ("a".to_owned(), "b".to_owned()),
            ("b".to_owned(), "c".to_owned()),
        ];
        assert!(closes_cycle(&edges, "c", "a"));
        assert!(closes_cycle(&edges, "a", "a"));
        assert!(closes_cycle(&edges, "b", "a"));
        assert!(!closes_cycle(&edges, "a", "c"));
        assert!(!closes_cycle(&[], "a", "b"));
    }

    fn file_context(dir: &tempfile::TempDir) -> StoreContext {
        let mut config = StoreContext::test_config();
        config.agent_dir = dir.path().to_string_lossy().into_owned();
        let path = crate::paths::gateway_database_path(dir.path());
        let ctx = StoreContext::new(
            open_connection(&path, config.busy_timeout_ms).expect("open the store"),
            config,
            StoreContext::test_identity(),
        );
        migrate(&ctx).expect("migrate");
        ctx
    }

    /// Another process's connection to the same store, as a newer binary would hold it.
    fn other_process(dir: &tempfile::TempDir) -> Connection {
        open_connection(&crate::paths::gateway_database_path(dir.path()), 50)
            .expect("second connection")
    }

    /// A newer binary's migration this one cannot read: it records no reader floor this binary meets (omo#14382).
    fn migrate_past_this_binary(connection: &Connection) {
        connection
            .execute_batch(&format!(
                "DELETE FROM gateway_meta WHERE key = 'reader_floor'; PRAGMA user_version = {}",
                GATEWAY_MIGRATIONS.len() + 1
            ))
            .expect("a newer binary migrates the store");
    }

    fn user_version(ctx: &StoreContext) -> Result<i64, StoreError> {
        Ok(ctx
            .one("SELECT user_version FROM pragma_user_version()", &[])?
            .map(|row| row_i64(&row, "user_version"))
            .unwrap_or(0))
    }

    #[test]
    fn a_write_lock_on_a_store_another_binary_migrated_is_refused_and_released() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = file_context(&dir);
        migrate_past_this_binary(&other_process(&dir));
        let error = begin_immediate(&ctx, "test", false).expect_err("refused under the lock");
        assert_eq!(error.code(), "gateway_schema_too_new");
        assert!(
            ctx.conn.is_autocommit(),
            "the refused write lock is released"
        );
    }

    #[test]
    fn an_op_reads_inside_the_snapshot_its_schema_check_opened() {
        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = file_context(&dir);
        let other = other_process(&dir);
        let seen = in_checked_snapshot(&ctx, || {
            migrate_past_this_binary(&other);
            user_version(&ctx)
        })
        .expect("the op runs on the store it checked");
        assert_eq!(seen, GATEWAY_MIGRATIONS.len() as i64);
        assert!(ctx.conn.is_autocommit(), "the snapshot ends with its op");
        let error = in_checked_snapshot(&ctx, || user_version(&ctx))
            .expect_err("the next op meets the newer store");
        assert_eq!(error.code(), "gateway_schema_too_new");
        assert!(
            ctx.conn.is_autocommit(),
            "a refused op leaves no snapshot open"
        );
    }

    // Upstream also counts one SELECT for the listing through a Sql subclass hook; this store has no statement hook.
    #[test]
    fn given_a_listing_during_a_hand_over_then_one_opener_query_reads_the_newest_creator_in_the_checked_snapshot()
     {
        use crate::thread::store_ledger_ops::{ThreadOpener, thread_openers};

        let dir = tempfile::tempdir().expect("temp dir");
        let ctx = file_context(&dir);
        let other = other_process(&dir);
        other
            .execute_batch(
                "INSERT INTO thread_creations (creator_durable_id, created_durable_id, created_at, creator_device) VALUES ('first', 'child', 7, 'dev-a'), ('second', 'child', 7, 'dev-b'), ('older', 'child', 3, NULL), ('lead', 'peer', 5, NULL), ('lead', 'outside', 1, NULL)",
            )
            .expect("seed openers");
        let mut ids = vec!["peer".to_owned(), "child".to_owned()];
        ids.extend((0..1000).map(|index| format!("missing-{index}")));
        ids.push("child".to_owned());
        let openers = in_checked_snapshot(&ctx, || {
            other
                .execute_batch(
                    "UPDATE thread_creations SET creator_durable_id = 'successor' WHERE creator_durable_id = 'second'",
                )
                .expect("another process hands over");
            thread_openers(&ctx, &ids)
        })
        .expect("openers");
        assert_eq!(
            openers,
            BTreeMap::from([
                (
                    "child".to_owned(),
                    ThreadOpener {
                        creator_durable_id: "second".to_owned(),
                        creator_device: Some("dev-b".to_owned()),
                        created_at: 7,
                    }
                ),
                (
                    "peer".to_owned(),
                    ThreadOpener {
                        creator_durable_id: "lead".to_owned(),
                        creator_device: None,
                        created_at: 5,
                    }
                ),
            ])
        );
        in_checked_snapshot(&ctx, || {
            assert!(thread_openers(&ctx, &[])?.is_empty());
            assert!(thread_openers(&ctx, &["outside-list".to_owned()])?.is_empty());
            assert_eq!(
                thread_openers(&ctx, &["child".to_owned()])?,
                BTreeMap::from([(
                    "child".to_owned(),
                    ThreadOpener {
                        creator_durable_id: "successor".to_owned(),
                        creator_device: Some("dev-b".to_owned()),
                        created_at: 7,
                    }
                )])
            );
            Ok(())
        })
        .expect("fresh snapshot");
        let fresh = in_checked_snapshot(&ctx, || thread_openers(&ctx, &ids)).expect("openers");
        assert_eq!(fresh["child"].creator_durable_id, "successor");
    }

    struct AccountFacts {
        home: String,
    }

    impl PlatformFacts for AccountFacts {
        fn platform(&self) -> maho_omo_agent_home::Platform {
            if cfg!(windows) {
                maho_omo_agent_home::Platform::Windows
            } else {
                maho_omo_agent_home::Platform::Linux
            }
        }
        fn uid(&self) -> Option<u32> {
            Some(1000)
        }
        fn env(&self, name: &str) -> Option<String> {
            (cfg!(windows) && name == "SystemRoot").then(|| r"C:\Windows".to_owned())
        }
        fn read_file(&self, _path: &str) -> Option<String> {
            Some(format!("me:x:1000:1000::{}:/bin/sh\n", self.home))
        }
        fn is_file(&self, path: &str) -> bool {
            cfg!(windows)
                && (path.ends_with(r"\System32\whoami.exe") || path.ends_with(r"\System32\reg.exe"))
        }
        fn run(&self, command: &str, _args: &[&str]) -> Option<String> {
            if !cfg!(windows) {
                return None;
            }
            if command.ends_with(r"\whoami.exe") {
                Some("\"USER\",\"S-1-5-21-1\"\n".to_owned())
            } else {
                Some(format!("    ProfileImagePath    REG_SZ    {}\n", self.home))
            }
        }
    }

    struct Account {
        _dir: tempfile::TempDir,
        home: std::path::PathBuf,
        facts: AccountFacts,
        source_build: BTreeMap<String, String>,
    }

    fn account() -> Account {
        let dir = tempfile::tempdir().expect("account home");
        let home = std::fs::canonicalize(dir.path()).expect("canonical home");
        let payload = home.join("payload");
        std::fs::create_dir_all(&payload).expect("payload dir");
        std::fs::write(
            payload.join("package.json"),
            r#"{"version":"0.0.0","omoBuild":{"command":"omob"}}"#,
        )
        .expect("dev build manifest");
        let source_build = BTreeMap::from([(
            "OMO_PACKAGE_DIR".to_owned(),
            payload.to_string_lossy().into_owned(),
        )]);
        let facts = AccountFacts {
            home: home.to_string_lossy().into_owned(),
        };
        Account {
            _dir: dir,
            home,
            facts,
            source_build,
        }
    }

    fn unmigrated_context(agent_dir: &Path) -> StoreContext {
        let mut config = StoreContext::test_config();
        config.agent_dir = agent_dir.to_string_lossy().into_owned();
        let path = crate::paths::gateway_database_path(agent_dir);
        StoreContext::new(
            open_connection(&path, config.busy_timeout_ms).expect("open the store"),
            config,
            StoreContext::test_identity(),
        )
    }

    #[test]
    fn a_source_build_refuses_to_migrate_the_shared_agent_dirs_store() {
        let account = account();
        let ctx = unmigrated_context(&account.home.join(".omo").join("agent"));
        let error = migrate_guarded(&ctx, &account.source_build, &account.facts)
            .expect_err("a source build must not migrate the shared store");
        assert_eq!(error.code(), "gateway_migration_failed");
        assert_eq!(user_version(&ctx).expect("user_version"), 0);
    }

    #[test]
    fn a_release_build_migrates_the_shared_agent_dirs_store() {
        let account = account();
        let ctx = unmigrated_context(&account.home.join(".omo").join("agent"));
        migrate_guarded(&ctx, &BTreeMap::new(), &account.facts).expect("release migrates");
        assert_eq!(
            user_version(&ctx).expect("user_version"),
            GATEWAY_MIGRATIONS.len() as i64
        );
    }

    #[test]
    fn a_source_build_migrates_an_isolated_agent_dirs_store() {
        let account = account();
        let ctx = unmigrated_context(&account.home.join("isolated-agent"));
        migrate_guarded(&ctx, &account.source_build, &account.facts)
            .expect("an isolated store may be migrated");
        assert_eq!(
            user_version(&ctx).expect("user_version"),
            GATEWAY_MIGRATIONS.len() as i64
        );
    }

    #[test]
    fn a_source_build_opens_a_shared_store_that_is_already_current() {
        let account = account();
        let ctx = unmigrated_context(&account.home.join(".omo").join("agent"));
        migrate_guarded(&ctx, &BTreeMap::new(), &account.facts).expect("release migrates");
        migrate_guarded(&ctx, &account.source_build, &account.facts)
            .expect("a current store needs no migration");
    }

    #[test]
    fn a_source_build_with_unreadable_account_homes_treats_every_store_as_shared() {
        let account = account();
        let ctx = unmigrated_context(&account.home.join("isolated-agent"));
        let blank = AccountFacts {
            home: String::new(),
        };
        let error = migrate_guarded(&ctx, &account.source_build, &blank)
            .expect_err("a store that cannot be proven isolated is shared");
        assert_eq!(error.code(), "gateway_migration_failed");
    }

    #[cfg(unix)]
    #[test]
    fn a_source_build_refuses_an_isolated_dir_whose_database_links_to_the_shared_one() {
        let account = account();
        let shared = account.home.join(".omo").join("agent");
        let shared_database = crate::paths::gateway_database_path(&shared);
        drop(open_connection(&shared_database, 50).expect("shared database"));
        let isolated = account.home.join("isolated-agent");
        std::fs::create_dir_all(crate::paths::gateway_root_directory(&isolated))
            .expect("isolated gateway dir");
        std::os::unix::fs::symlink(
            &shared_database,
            crate::paths::gateway_database_path(&isolated),
        )
        .expect("link the database");
        let ctx = unmigrated_context(&isolated);
        let error = migrate_guarded(&ctx, &account.source_build, &account.facts)
            .expect_err("the linked database is the shared one");
        assert_eq!(error.code(), "gateway_migration_failed");
        assert_eq!(user_version(&ctx).expect("user_version"), 0);
    }
}
