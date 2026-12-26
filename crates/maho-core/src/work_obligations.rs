//! A session's durable work registry. Tokens never acknowledge their own delivery.
use crate::work_custody_record::{
    CustodyPayload, CustodyState as State, ObligationKind, WorkCustodyRecord, custody_is_open,
    persisted_custody, read_work_custody,
};
pub use maho_ext_api::{
    ENGINE_CUSTODY_KEY_PREFIXES, ENGINE_DELIVERY_KEY_PREFIX, WAKE_SOURCE_KEY_PREFIX,
};
use serde_json::Value;
use std::collections::{BTreeMap, BTreeSet};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TicketAdmission {
    Admitted,
    Unknown,
    Closed,
    Consumed,
    Delivering,
}
/// Why a send's ticket was refused: its admission, or a re-send whose items differ from the queued message's
/// (senpi `DeliveryTicketRefusal`, senpi#4106).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryTicketRefusal {
    Admission(TicketAdmission),
    DifferentItems,
}
impl std::fmt::Display for DeliveryTicketRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Admission(TicketAdmission::Admitted) => "admitted",
            Self::Admission(TicketAdmission::Unknown) => "unknown",
            Self::Admission(TicketAdmission::Closed) => "closed",
            Self::Admission(TicketAdmission::Consumed) => "consumed",
            Self::Admission(TicketAdmission::Delivering) => "delivering",
            Self::DifferentItems => "different_items",
        })
    }
}
#[derive(Debug, Clone, thiserror::Error)]
#[error("Delivery ticket {ticket_id} was refused: {reason}")]
pub struct DeliveryTicketRefused {
    pub ticket_id: String,
    pub reason: DeliveryTicketRefusal,
}
#[derive(Debug, Clone, thiserror::Error)]
#[error("Work custody is no longer owned: {key}")]
pub struct CustodyViolation {
    pub key: String,
}
pub trait CustodyStore: Send {
    fn entries(&self) -> Vec<Value>;
    fn append(&mut self, record: &WorkCustodyRecord) -> Result<(), String>;
    fn changed(&mut self);
}
#[derive(Debug, Clone)]
pub struct ObligationToken {
    pub id: String,
}
pub struct SessionWorkObligations {
    records: BTreeMap<String, WorkCustodyRecord>,
    unpersisted: BTreeMap<String, WorkCustodyRecord>,
    delivering: BTreeSet<String>,
    sending: BTreeSet<String>,
    published_sources: BTreeSet<String>,
    /// The tickets whose custody closed, restoration's fold included (senpi#7784): all admission and the ticket
    /// transitions read of a closed record. A record without a ticket leaves nothing here.
    closed_tickets: crate::entry_id_set::EntryIdSet,
    store: Box<dyn CustodyStore>,
}
impl SessionWorkObligations {
    pub fn new(store: Box<dyn CustodyStore>) -> Self {
        Self::restored(store, crate::entry_id_set::EntryIdSet::default())
    }

    /// senpi `SessionWorkObligations(store, entries, closedTickets)`: the tickets the restoration history folded as
    /// closed arrive here, so `admission` answers `closed` for a ticket whose record the fold dropped (senpi#7784).
    pub fn restored(
        store: Box<dyn CustodyStore>,
        closed_tickets: crate::entry_id_set::EntryIdSet,
    ) -> Self {
        let mut registry = Self {
            records: BTreeMap::new(),
            unpersisted: BTreeMap::new(),
            delivering: BTreeSet::new(),
            sending: BTreeSet::new(),
            published_sources: BTreeSet::new(),
            closed_tickets,
            store,
        };
        // `keep` is what makes a restored closed record leave memory again: only an open record stays whole.
        let entries = registry.store.entries();
        for entry in entries {
            if entry["type"] == "custom"
                && entry["customType"] == "work-custody"
                && let Some(record) = read_work_custody(&entry["data"])
            {
                registry.keep(record);
            }
        }
        registry
    }
    pub fn active(&self) -> Vec<&WorkCustodyRecord> {
        self.records
            .values()
            .filter(|r| custody_is_open(r))
            .collect()
    }
    pub fn active_count(&self) -> f64 {
        self.active()
            .iter()
            .map(|r| r.active_count.unwrap_or(1.))
            .sum()
    }
    pub fn persisted(&self) -> bool {
        self.unpersisted.is_empty()
    }
    pub fn open(
        &mut self,
        key: &str,
        kind: ObligationKind,
        detail: Option<String>,
    ) -> ObligationToken {
        if let Some(r) = self.active().into_iter().find(|r| r.key == key) {
            return ObligationToken { id: r.id.clone() };
        }
        let mut record = fresh(key, kind);
        record.detail = detail;
        let id = record.id.clone();
        if key.starts_with(ENGINE_DELIVERY_KEY_PREFIX) {
            self.sending.insert(id.clone());
        }
        self.install(record);
        self.store.changed();
        ObligationToken { id }
    }

    /// senpi `admitExternal` (senpi#7964): retains an external delivery's custody in one step - queued, with its
    /// payload, and without opening an engine delivery send - so a crash before the entry is written replays it. A
    /// transcript refusal can make the admission retryable before its ticket is consumed, so the active record for
    /// the same key keeps its ticket (senpi's `active.find(...).ticketId ?? randomUUID()`). `None` when the record
    /// could not be persisted yet, which upstream raises as `ExternalCustodyRefused`.
    pub fn admit_external(&mut self, key: &str, payload: CustodyPayload) -> Option<String> {
        let existing = self.active().into_iter().find(|r| r.key == key).cloned();
        let ticket = existing
            .as_ref()
            .and_then(|r| r.ticket_id.clone())
            .unwrap_or_else(|| uuid::Uuid::new_v4().to_string());
        let mut record = existing.unwrap_or_else(|| fresh(key, ObligationKind::Background));
        record.ticket_id = Some(ticket.clone());
        record.state = State::Queued;
        record.payload = Some(payload);
        record.delivery = None;
        // Upstream's `install(record, true)`: `requirePersistence` makes a refused write throw instead of leaving
        // the record merely unpersisted, since a ticket nobody can read back after a restart must not be handed out.
        let id = record.id.clone();
        self.install(record);
        self.store.changed();
        (!self.unpersisted.contains_key(&id)).then_some(ticket)
    }

    pub fn is_delivery_in_flight(&self, record: &WorkCustodyRecord) -> bool {
        if !record.key.starts_with(ENGINE_DELIVERY_KEY_PREFIX) {
            return false;
        }
        self.sending.contains(&record.id)
            || record
                .ticket_id
                .as_deref()
                .is_some_and(|ticket| self.delivering.contains(ticket))
    }

    pub fn is_consumed_by(&self, record: &WorkCustodyRecord, run_id: Option<&str>) -> bool {
        let Some(run_id) = run_id else {
            return false;
        };
        record.key.starts_with(ENGINE_DELIVERY_KEY_PREFIX)
            && record.state == State::Consumed
            && record.run_id.as_deref() == Some(run_id)
    }
    /// `items`: the producer's named items (`items`, else legacy `monitors`, senpi#4106); a change in ids,
    /// descriptions or omitted count republishes even when the count holds.
    pub fn sync_source(
        &mut self,
        source: &str,
        kind: ObligationKind,
        active_count: f64,
        items: Option<&Value>,
    ) {
        let key = format!("{WAKE_SOURCE_KEY_PREFIX}{source}");
        self.published_sources.insert(key.clone());
        let current = self.active().into_iter().find(|r| r.key == key).cloned();
        if active_count <= 0. {
            if let Some(r) = current {
                self.close(&r.id, State::Passive, None)
                    .expect("active record");
            }
            return;
        }
        let detail = crate::lifecycle_wait_items::normalize_wait_items(items, None);
        let signature = crate::lifecycle_wait_items::wait_item_signature(&detail);
        if current.as_ref().is_some_and(|r| {
            r.active_count == Some(active_count)
                && r.kind == kind
                && crate::lifecycle_wait_items::wait_item_signature(
                    &crate::lifecycle_wait_items::WaitSourceItems {
                        items: r.items.clone(),
                        omitted_items: r.omitted_items,
                    },
                ) == signature
        }) {
            return;
        }
        let mut record = current.unwrap_or_else(|| fresh(&key, kind));
        record.kind = kind;
        record.source = Some(source.into());
        record.active_count = Some(active_count);
        record.items = detail.items;
        record.omitted_items = detail.omitted_items;
        self.install(record);
        self.store.changed();
    }
    pub fn retire_restored_sources(&mut self) {
        let ids: Vec<_> = self
            .active()
            .into_iter()
            .filter(|r| {
                r.key.starts_with(WAKE_SOURCE_KEY_PREFIX)
                    && !self.published_sources.contains(&r.key)
            })
            .map(|r| r.id.clone())
            .collect();
        for id in ids {
            self.close(&id, State::Passive, None)
                .expect("active record");
        }
    }
    pub fn admission(&self, ticket: &str) -> TicketAdmission {
        let Some(r) = self
            .records
            .values()
            .find(|r| r.ticket_id.as_deref() == Some(ticket))
        else {
            return if self.closed_tickets.has(ticket) {
                TicketAdmission::Closed
            } else {
                TicketAdmission::Unknown
            };
        };
        if !custody_is_open(r) {
            TicketAdmission::Closed
        } else if r.state == State::Consumed {
            TicketAdmission::Consumed
        } else if self.delivering.contains(ticket) {
            TicketAdmission::Delivering
        } else {
            TicketAdmission::Admitted
        }
    }
    pub fn queue(
        &mut self,
        ticket: &str,
        payload: CustodyPayload,
    ) -> Result<bool, CustodyViolation> {
        match self.admission(ticket) {
            TicketAdmission::Unknown => return Err(violation(ticket)),
            TicketAdmission::Admitted => {}
            _ => return Ok(false),
        }
        let Some(mut r) = self.ticket_record(ticket)? else {
            return Ok(false);
        };
        // A restored queued ticket is re-sent plain; it keeps the item ids its batch was recorded with (senpi#4106).
        let mut payload = payload;
        if payload.item_ids.is_none() && r.state == State::Queued {
            payload.item_ids = r.payload.as_ref().and_then(|p| p.item_ids.clone());
        }
        let record_id = r.id.clone();
        // External admission may already have journaled this exact record (senpi#9305); a refused write has not.
        if r.state != State::Queued
            || r.delivery.is_some()
            || r.payload.as_ref() != Some(&payload)
            || self.unpersisted.contains_key(&record_id)
        {
            r.state = State::Queued;
            r.payload = Some(payload);
            r.delivery = None;
            self.install(r);
        }
        self.delivering.insert(ticket.into());
        self.sending.remove(&record_id);
        self.store.changed();
        Ok(true)
    }
    /// The item ids a queued ticket's batch was recorded with, if any.
    pub fn queued_item_ids(&self, ticket: &str) -> Option<Vec<String>> {
        let record = self
            .records
            .values()
            .find(|r| r.ticket_id.as_deref() == Some(ticket))?;
        if record.state != State::Queued {
            return None;
        }
        record.payload.as_ref()?.item_ids.clone()
    }
    pub fn end_delivery(&mut self, ticket: &str) {
        if !self.delivering.remove(ticket) {
            return;
        }
        let should_notify = self
            .records
            .values()
            .find(|r| r.ticket_id.as_deref() == Some(ticket))
            .is_some_and(|r| custody_is_open(r) && r.state != State::Consumed);
        if should_notify {
            self.store.changed();
        }
    }
    pub fn passive(&mut self, ticket: &str) -> Result<(), CustodyViolation> {
        let Some(r) = self.ticket_record(ticket)? else {
            return Ok(());
        };
        if custody_is_open(&r) {
            self.close(&r.id, State::Passive, None)?;
        }
        Ok(())
    }
    pub fn consumed(
        &mut self,
        ticket: &str,
        run_id: &str,
        transcript_entry_id: &str,
    ) -> Result<(), CustodyViolation> {
        let Some(mut r) = self.ticket_record(ticket)? else {
            return Ok(());
        };
        if !custody_is_open(&r) || r.state == State::Consumed {
            return Ok(());
        }
        r.state = State::Consumed;
        r.run_id = Some(run_id.into());
        r.transcript_entry_id = Some(transcript_entry_id.into());
        r.delivery = None;
        self.install(r);
        self.store.changed();
        Ok(())
    }
    pub fn failed(&mut self, ticket: &str) -> Result<(), CustodyViolation> {
        let Some(mut r) = self.ticket_record(ticket)? else {
            return Ok(());
        };
        if !custody_is_open(&r) || r.state == State::Consumed {
            return Ok(());
        }
        r.state = State::Queued;
        r.delivery = Some("failed".into());
        self.install(r);
        self.store.changed();
        Ok(())
    }
    pub fn held(&mut self, ticket: &str, notice: &str) -> Result<(), CustodyViolation> {
        let Some(r) = self.ticket_record(ticket)? else {
            return Ok(());
        };
        if custody_is_open(&r) {
            self.close(&r.id, State::Held, Some(notice.into()))?;
        }
        Ok(())
    }
    pub fn retire(&mut self, ticket: &str) -> Result<(), CustodyViolation> {
        let Some(mut r) = self.ticket_record(ticket)? else {
            return Ok(());
        };
        if !custody_is_open(&r) || r.state == State::Consumed {
            return Ok(());
        }
        r.state = State::Open;
        r.delivery = Some("retired".into());
        r.payload = None;
        self.install(r);
        self.store.changed();
        Ok(())
    }
    pub fn cancel(&mut self, ticket: &str) -> Result<(), CustodyViolation> {
        let Some(r) = self.ticket_record(ticket)? else {
            return Ok(());
        };
        if custody_is_open(&r) && r.state != State::Consumed {
            self.close(&r.id, State::Cancelled, None)?;
        }
        Ok(())
    }
    pub fn settle_run(&mut self, run: &str) {
        let records: Vec<_> = self
            .active()
            .into_iter()
            .filter(|r| r.state == State::Consumed && r.run_id.as_deref() == Some(run))
            .cloned()
            .collect();
        for mut r in records {
            r.state = State::Settled;
            self.install(r);
        }
        self.store.changed();
    }
    /// Settles the custody of runs that ended. The current run's own consumed custody stays unsettled while the
    /// restored transcript does not show that run over (`current_run_ended`, senpi#9537); one it shows answered or
    /// idle is settled so a crash-recovery restore reads it as over rather than interrupted.
    pub fn settle_ended_runs(&mut self, current_run_id: Option<&str>, current_run_ended: bool) {
        let Some(current_run_id) = current_run_id else {
            return;
        };
        let ended: Vec<_> = self
            .active()
            .into_iter()
            .filter(|r| {
                r.state == State::Consumed
                    && (r.run_id.as_deref() != Some(current_run_id) || current_run_ended)
            })
            .cloned()
            .collect();
        if ended.is_empty() {
            return;
        }
        for mut r in ended {
            r.state = State::Settled;
            self.install(r);
        }
        self.store.changed();
    }
    fn install(&mut self, record: WorkCustodyRecord) {
        let record = persisted_custody(record);
        if self.store.append(&record).is_ok() {
            self.unpersisted.remove(&record.id);
        } else {
            self.unpersisted.insert(record.id.clone(), record.clone());
        }
        self.keep(record);
    }

    /// senpi `keep`: open custody stays whole and takes its ticket back out of the closed set; a closed record leaves
    /// memory and leaves only its ticket, as a hash (senpi#7603, senpi#7784). The journal is untouched - the record is
    /// appended as written above - so a reader or a replay still sees the closed record. A closed record without a
    /// ticket leaves nothing behind.
    fn keep(&mut self, record: WorkCustodyRecord) {
        let id = record.id.clone();
        if custody_is_open(&record) {
            if let Some(ticket) = &record.ticket_id {
                self.closed_tickets.delete(ticket);
            }
            self.records.insert(id, record);
            return;
        }
        self.records.remove(&id);
        if let Some(ticket) = &record.ticket_id {
            self.closed_tickets.add(ticket);
        }
    }
    pub fn flush(&mut self) -> Result<(), String> {
        let pending: Vec<_> = self.unpersisted.values().cloned().collect();
        for r in pending {
            self.store.append(&r)?;
            self.unpersisted.remove(&r.id);
        }
        Ok(())
    }
    /// An id-based custody lookup: a closed record leaves memory (senpi#7784), so it is reported as a violation
    /// naming the id rather than the record's key, and a never-held id is the same violation. Callers that only
    /// know a ticket, not an id, go through `ticket_record`, which answers `None` for a closed ticket.
    fn owned(&self, id: &str) -> Result<WorkCustodyRecord, CustodyViolation> {
        let r = self.records.get(id);
        r.filter(|r| custody_is_open(r))
            .cloned()
            .ok_or_else(|| violation(r.map_or(id, |r| &r.key)))
    }
    /// The open record of a ticket. `None` for a ticket whose custody closed: only its ticket hash is left, and every
    /// transition on it is a no-op (senpi `ticketRecord`). `Err` for one this registry never held.
    fn ticket_record(&self, ticket: &str) -> Result<Option<WorkCustodyRecord>, CustodyViolation> {
        if let Some(record) = self
            .records
            .values()
            .find(|r| r.ticket_id.as_deref() == Some(ticket))
        {
            return Ok(Some(record.clone()));
        }
        if self.closed_tickets.has(ticket) {
            return Ok(None);
        }
        Err(violation(ticket))
    }
    fn close(
        &mut self,
        id: &str,
        state: State,
        notice_id: Option<String>,
    ) -> Result<(), CustodyViolation> {
        let mut r = self.owned(id)?;
        self.sending.remove(id);
        r.state = state;
        if notice_id.is_some() {
            r.notice_id = notice_id;
        }
        self.install(r);
        self.store.changed();
        Ok(())
    }
}
impl ObligationToken {
    pub fn transfer(
        &self,
        registry: &mut SessionWorkObligations,
        key: &str,
        kind: Option<ObligationKind>,
    ) -> Result<Self, CustodyViolation> {
        let mut current = registry.owned(&self.id)?;
        if current.key == key {
            return Err(violation(key));
        }
        let next = registry
            .active()
            .into_iter()
            .find(|r| r.key == key)
            .cloned()
            .unwrap_or_else(|| fresh(key, kind.unwrap_or(current.kind)));
        let id = next.id.clone();
        registry.install(next);
        current.state = State::Cancelled;
        registry.install(current);
        registry.store.changed();
        Ok(Self { id })
    }
    pub fn ticket(
        &self,
        registry: &mut SessionWorkObligations,
    ) -> Result<String, CustodyViolation> {
        let mut r = registry.owned(&self.id)?;
        if let Some(ticket) = r.ticket_id {
            return Ok(ticket);
        }
        let ticket = uuid::Uuid::new_v4().to_string();
        r.state = State::Queued;
        r.ticket_id = Some(ticket.clone());
        registry.install(r);
        registry.store.changed();
        Ok(ticket)
    }
    pub fn held_as_notice(
        &self,
        registry: &mut SessionWorkObligations,
        notice: &str,
    ) -> Result<(), CustodyViolation> {
        registry.close(&self.id, State::Held, Some(notice.into()))
    }
    pub fn close(
        &self,
        registry: &mut SessionWorkObligations,
        reason: State,
    ) -> Result<(), CustodyViolation> {
        let reason = match reason {
            State::Consumed => State::Settled,
            State::Settled | State::Held | State::Cancelled | State::Passive => reason,
            _ => return Err(violation(&self.id)),
        };
        registry.close(&self.id, reason, None)
    }
}
fn violation(key: &str) -> CustodyViolation {
    CustodyViolation { key: key.into() }
}
fn fresh(key: &str, kind: ObligationKind) -> WorkCustodyRecord {
    WorkCustodyRecord {
        id: uuid::Uuid::new_v4().to_string(),
        key: key.into(),
        kind,
        state: State::Open,
        source: None,
        active_count: None,
        items: None,
        omitted_items: None,
        detail: None,
        ticket_id: None,
        payload: None,
        run_id: None,
        transcript_entry_id: None,
        notice_id: None,
        delivery: None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct Data {
        entries: Vec<Value>,
        fail: bool,
        changed: usize,
    }
    struct Store(Arc<Mutex<Data>>);
    impl CustodyStore for Store {
        fn entries(&self) -> Vec<Value> {
            self.0.lock().unwrap().entries.clone()
        }
        fn append(&mut self, r: &WorkCustodyRecord) -> Result<(), String> {
            let mut data = self.0.lock().unwrap();
            if data.fail {
                return Err("write refused".into());
            }
            data.entries
                .push(serde_json::json!({"type":"custom","customType":"work-custody","data":r}));
            Ok(())
        }
        fn changed(&mut self) {
            self.0.lock().unwrap().changed += 1;
        }
    }
    fn registry() -> (SessionWorkObligations, Arc<Mutex<Data>>) {
        let data = Arc::new(Mutex::new(Data::default()));
        (
            SessionWorkObligations::new(Box::new(Store(data.clone()))),
            data,
        )
    }
    fn payload() -> CustodyPayload {
        CustodyPayload {
            message: serde_json::json!({"customType":"work","content":"done","display":false}),
            deliver_as: None,
            item_ids: None,
        }
    }
    #[test]
    fn admission_and_delivery_require_explicit_acknowledgment() {
        let (mut r, _) = registry();
        assert_eq!(r.admission("missing"), TicketAdmission::Unknown);
        assert!(r.queue("missing", payload()).is_err());
        let token = r.open("child", ObligationKind::Children, None);
        let ticket = token.ticket(&mut r).unwrap();
        assert_eq!(token.ticket(&mut r).unwrap(), ticket);
        assert!(r.queue(&ticket, payload()).unwrap());
        assert_eq!(r.admission(&ticket), TicketAdmission::Delivering);
        assert!(!r.queue(&ticket, payload()).unwrap());
        r.end_delivery(&ticket);
        r.failed(&ticket).unwrap();
        assert!(r.queue(&ticket, payload()).unwrap());
        r.consumed(&ticket, "run", "entry").unwrap();
        r.cancel(&ticket).unwrap();
        r.retire(&ticket).unwrap();
        assert_eq!(r.admission(&ticket), TicketAdmission::Consumed);
        assert_eq!(r.active_count(), 1.);
        r.settle_run("other");
        assert_eq!(r.active_count(), 1.);
        r.settle_run("run");
        assert_eq!(r.admission(&ticket), TicketAdmission::Closed);
        assert_eq!(r.active_count(), 0.);
    }
    /// senpi `admitExternal`: a retained external delivery is queued with its payload in one step, keeps its ticket
    /// when the same key is admitted again (a retry before consumption), and is not an engine send in flight.
    #[test]
    fn admitted_external_delivery_is_queued_with_its_ticket() {
        let (mut r, data) = registry();
        let ticket = r.admit_external("delivery:notice:n-1", payload()).unwrap();
        assert_eq!(r.admission(&ticket), TicketAdmission::Admitted);
        let record = r.active().into_iter().next().expect("record").clone();
        assert_eq!(record.state, State::Queued);
        assert_eq!(record.ticket_id.as_deref(), Some(ticket.as_str()));
        assert!(record.payload.is_some());
        assert!(!r.is_delivery_in_flight(&record));
        assert_eq!(
            r.admit_external("delivery:notice:n-1", payload())
                .as_deref(),
            Some(ticket.as_str())
        );
        assert_eq!(r.active_count(), 1.);
        // Persistence is what makes the ticket trustworthy: a refused write reports it as not retained.
        data.lock().unwrap().fail = true;
        assert!(r.admit_external("delivery:notice:n-2", payload()).is_none());
        assert!(!r.persisted());
    }
    #[test]
    fn persistence_failure_preserves_live_work_and_flush_retries() {
        let (mut r, data) = registry();
        data.lock().unwrap().fail = true;
        let token = r.open("work", ObligationKind::Background, None);
        assert!(!r.persisted());
        assert_eq!(r.active_count(), 1.);
        assert!(r.flush().is_err());
        data.lock().unwrap().fail = false;
        r.flush().unwrap();
        assert!(r.persisted());
        let next = token.transfer(&mut r, "next", None).unwrap();
        assert!(token.ticket(&mut r).is_err());
        assert!(next.transfer(&mut r, "next", None).is_err());
        let restored = SessionWorkObligations::new(Box::new(Store(data)));
        assert_eq!(restored.active_count(), 1.);
    }
    #[test]
    fn restored_sources_retire_only_if_not_republished() {
        let (mut r, data) = registry();
        r.sync_source("a", ObligationKind::Children, 2., None);
        r.sync_source("b", ObligationKind::Background, 3., None);
        let mut restored = SessionWorkObligations::new(Box::new(Store(data)));
        restored.sync_source("a", ObligationKind::Children, 2., None);
        restored.retire_restored_sources();
        assert_eq!(restored.active_count(), 2.);
        restored.sync_source("a", ObligationKind::Children, 0., None);
        assert_eq!(restored.active_count(), 0.);
    }
    /// senpi test/suite/regressions/4106-named-waits.test.ts: an item change republishes at the same count and
    /// survives a restart.
    #[test]
    fn source_items_republish_and_restore() {
        let (mut r, data) = registry();
        r.sync_source(
            "m",
            ObligationKind::Background,
            1.,
            Some(&serde_json::json!([{"id": "a"}])),
        );
        let before = data.lock().unwrap().entries.len();
        r.sync_source(
            "m",
            ObligationKind::Background,
            1.,
            Some(&serde_json::json!([{"id": "a"}])),
        );
        assert_eq!(data.lock().unwrap().entries.len(), before);
        r.sync_source(
            "m",
            ObligationKind::Background,
            1.,
            Some(&serde_json::json!([{"id": "b", "description": "d"}])),
        );
        assert_eq!(data.lock().unwrap().entries.len(), before + 1);
        let restored = SessionWorkObligations::new(Box::new(Store(data)));
        assert_eq!(
            restored.active()[0].items.as_ref().expect("items")[0].id,
            "b"
        );
    }
    /// senpi test/suite/regressions/4106-itemized-resend.test.ts: a plain re-send keeps the queued item ids.
    #[test]
    fn a_plain_resend_keeps_the_queued_item_ids() {
        let (mut r, _) = registry();
        let token = r.open("work", ObligationKind::Background, None);
        let ticket = token.ticket(&mut r).unwrap();
        let mut itemized = payload();
        itemized.item_ids = Some(vec!["i1".into()]);
        r.queue(&ticket, itemized).unwrap();
        assert_eq!(r.queued_item_ids(&ticket), Some(vec!["i1".to_owned()]));
        r.end_delivery(&ticket);
        r.queue(&ticket, payload()).unwrap();
        assert_eq!(r.queued_item_ids(&ticket), Some(vec!["i1".to_owned()]));
    }
    /// senpi#9305: the delivery body is journaled by the queued transition only, and once.
    #[test]
    fn only_a_queued_record_journals_its_payload() {
        let (mut r, data) = registry();
        let ticket = r.admit_external("delivery:notice:n-1", payload()).unwrap();
        assert!(r.queue(&ticket, payload()).unwrap());
        r.consumed(&ticket, "run", "entry").unwrap();
        r.settle_run("run");
        let journaled: Vec<bool> = data
            .lock()
            .unwrap()
            .entries
            .iter()
            .map(|entry| entry["data"]["payload"].is_object())
            .collect();
        assert_eq!(journaled, [true, false, false]);
    }
    #[test]
    fn queueing_journals_a_record_whose_last_write_was_refused() {
        let (mut r, data) = registry();
        let ticket = r.admit_external("delivery:notice:n-1", payload()).unwrap();
        let mut newer = payload();
        newer.message["content"] = serde_json::json!("newer");
        data.lock().unwrap().fail = true;
        assert!(
            r.admit_external("delivery:notice:n-1", newer.clone())
                .is_none()
        );
        data.lock().unwrap().fail = false;

        assert!(r.queue(&ticket, newer).unwrap());

        assert!(r.persisted());
        let journaled = data.lock().unwrap().entries.last().cloned().unwrap();
        assert_eq!(journaled["data"]["payload"]["message"]["content"], "newer");
    }
    #[test]
    fn retirement_and_notices_close_the_expected_states() {
        let (mut r, _) = registry();
        let token = r.open("work", ObligationKind::Background, None);
        let ticket = token.ticket(&mut r).unwrap();
        r.queue(&ticket, payload()).unwrap();
        r.end_delivery(&ticket);
        r.retire(&ticket).unwrap();
        assert_eq!(r.admission(&ticket), TicketAdmission::Admitted);
        assert!(r.active()[0].payload.is_none());
        r.held(&ticket, "notice").unwrap();
        assert_eq!(r.admission(&ticket), TicketAdmission::Closed);
    }

    /// senpi#7784/#7621: a closed record leaves memory and leaves only its ticket hash, which still answers `closed`,
    /// and a re-queue on it is refused. A record opening the same ticket takes it back out.
    #[test]
    fn a_closed_record_leaves_memory_and_its_ticket_still_reads_closed() {
        let (mut r, data) = registry();
        let token = r.open("work", ObligationKind::Background, None);
        let ticket = token.ticket(&mut r).unwrap();
        r.queue(&ticket, payload()).unwrap();
        r.end_delivery(&ticket);
        r.passive(&ticket).unwrap();
        assert_eq!(r.admission(&ticket), TicketAdmission::Closed);
        assert!(r.active().is_empty(), "a closed record is not held");
        assert!(
            !r.queue(&ticket, payload()).unwrap(),
            "a closed ticket takes no delivery"
        );
        // The journal keeps the record as written, so a reader or a replay still sees it.
        assert!(
            data.lock()
                .unwrap()
                .entries
                .iter()
                .any(|e| e["data"]["state"] == "passive")
        );
        // A restored registry rebuilds the closed ticket from the entries it reads, without holding the record.
        let restored = SessionWorkObligations::new(Box::new(Store(data)));
        assert_eq!(restored.admission(&ticket), TicketAdmission::Closed);
        assert!(restored.active().is_empty());
    }
    /// senpi#7784: once a custody closes, its id-based token ops (id `owned`) answer a `CustodyViolation` instead of
    /// silently resurrecting or reusing the closed record. Ticket-based transitions are the no-op path.
    #[test]
    fn a_closed_custody_token_is_not_reused() {
        let (mut r, _) = registry();
        let token = r.open("work", ObligationKind::Background, None);
        let ticket = token.ticket(&mut r).unwrap();
        r.queue(&ticket, payload()).unwrap();
        r.end_delivery(&ticket);
        r.passive(&ticket).unwrap();
        assert_eq!(r.admission(&ticket), TicketAdmission::Closed);
        assert!(
            token.ticket(&mut r).is_err(),
            "ticket on closed custody is a violation"
        );
        assert!(
            token.close(&mut r, State::Cancelled).is_err(),
            "close on closed custody is a violation"
        );
        assert!(
            token.held_as_notice(&mut r, "notice").is_err(),
            "notice on closed custody is a violation"
        );
        assert!(
            token.transfer(&mut r, "other", None).is_err(),
            "transfer on closed custody is a violation"
        );
    }
    /// senpi#7784: the tickets the fold closed reach the registry (via `LifecycleFold::closed_tickets`/`closed_tickets_of`),
    /// so a ticket whose record the fold dropped still reads `closed` instead of `unknown`.
    #[test]
    fn fold_closed_tickets_reach_the_registry_and_take_a_resend_to_closed() {
        let mut closed = crate::entry_id_set::EntryIdSet::new();
        closed.add("folded");
        let registry = SessionWorkObligations::restored(
            Box::new(Store(Arc::new(Mutex::new(Data::default())))),
            closed,
        );
        assert_eq!(registry.admission("folded"), TicketAdmission::Closed);
        assert_eq!(registry.admission("unknown"), TicketAdmission::Unknown);
    }

    /// senpi#7784: when the store no longer returns the closed record (the fold dropped it), the fold's own closed
    /// ticket set, derived from the entries via `closed_tickets_of`, is enough to answer `closed`.
    #[test]
    fn the_fold_alone_closes_a_ticket_whose_record_left_the_store() {
        let entries = vec![serde_json::json!({
            "type": "custom",
            "customType": "work-custody",
            "data": {
                "sessionId": "s",
                "id": "w1",
                "key": "delivery:peer-1",
                "kind": "background",
                "state": "passive",
                "ticketId": "folded-ticket",
            }
        })];
        let closed = crate::lifecycle_history::closed_tickets_of(&entries, "s");
        assert!(closed.has("folded-ticket"));
        let registry = SessionWorkObligations::restored(
            Box::new(Store(Arc::new(Mutex::new(Data::default())))),
            closed,
        );
        assert_eq!(registry.admission("folded-ticket"), TicketAdmission::Closed);
        assert!(registry.active().is_empty());
    }

    #[test]
    fn settle_ended_runs_settles_only_other_runs_and_tracks_in_flight_delivery() {
        let (mut r, _) = registry();
        let old = r.open("delivery:old", ObligationKind::Background, None);
        let old_ticket = old.ticket(&mut r).unwrap();
        assert!(r.is_delivery_in_flight(r.active()[0]));
        r.queue(&old_ticket, payload()).unwrap();
        assert!(r.is_delivery_in_flight(r.active()[0]));
        r.consumed(&old_ticket, "run-1", "entry-1").unwrap();
        r.end_delivery(&old_ticket);
        assert!(!r.is_delivery_in_flight(r.active()[0]));
        assert!(r.is_consumed_by(r.active()[0], Some("run-1")));
        assert!(!r.is_consumed_by(r.active()[0], Some("run-2")));

        let cur = r.open("delivery:cur", ObligationKind::Background, None);
        let cur_ticket = cur.ticket(&mut r).unwrap();
        r.queue(&cur_ticket, payload()).unwrap();
        r.consumed(&cur_ticket, "run-2", "entry-2").unwrap();
        r.end_delivery(&cur_ticket);

        r.settle_ended_runs(Some("run-2"), false);
        let active = r.active();
        assert_eq!(active.len(), 1);
        assert_eq!(active[0].run_id.as_deref(), Some("run-2"));

        r.settle_ended_runs(Some("run-2"), true);
        assert!(r.active().is_empty());
    }
}
