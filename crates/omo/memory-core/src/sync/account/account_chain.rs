//! Source: packages/memory-core/src/sync/account/account-chain.ts.
// allow: SIZE_OK - chain verification, held rows and retries form one ordered state machine.

use super::http::AccountHttp;
use crate::sync::{
    crypto::{
        anchor::ChainAnchor,
        chain::{AcceptedBatch, AppendOutcome, ChainState, ChainStep, append_entries, empty_chain},
        entry::{BatchEntry, SyncEntry},
        rejection::RejectionCounter,
    },
    engine::error::{EngineError, EngineResult},
    keyring_port::DeviceKeyring,
    recovery::{
        keyring_append::own_material,
        served_chain::{committed_wrap, expected_history},
    },
};
use std::{collections::BTreeMap, rc::Rc};

pub const DISAGREEMENT_BACKOFF_MS: u64 = 60_000;
const DISAGREEMENT_BACKOFF_MAX_MS: u64 = 30 * 60_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum HeldReason {
    Unreadable,
    Inconsistent,
}

#[derive(Clone, Debug)]
pub enum ChainPosition {
    Batch(AcceptedBatch),
    Keyring,
    Vetoed,
    Refused(&'static str),
    Pending(HeldReason),
    Unknown,
}

#[derive(Clone, Copy)]
struct HeldPosition {
    from: u64,
    reason: HeldReason,
}

struct Disagreement {
    seq: u64,
    entries: serde_json::Value,
    keys: String,
    delay: u64,
    retry_at: u64,
}

pub struct AccountChain {
    pub account: String,
    state: ChainState,
    keyring: Rc<dyn DeviceKeyring>,
    http: AccountHttp,
    now: Rc<dyn Fn() -> u64>,
    rejections: RejectionCounter,
    positions: BTreeMap<u64, ChainPosition>,
    links: BTreeMap<u64, String>,
    refused_at: Option<u64>,
    held: Option<HeldPosition>,
    disagreement: Option<Disagreement>,
    keys: BTreeMap<u64, Vec<u8>>,
    keys_epoch: Option<u64>,
}
pub async fn open_account_chain(
    account: String,
    anchor: ChainAnchor,
    keyring: Rc<dyn DeviceKeyring>,
    http: AccountHttp,
    rejections: RejectionCounter,
) -> EngineResult<AccountChain> {
    open_account_chain_with_clock(account, anchor, keyring, http, rejections, None).await
}

pub async fn open_account_chain_with_clock(
    account: String,
    anchor: ChainAnchor,
    keyring: Rc<dyn DeviceKeyring>,
    http: AccountHttp,
    rejections: RejectionCounter,
    now: Option<Rc<dyn Fn() -> u64>>,
) -> EngineResult<AccountChain> {
    let mut chain = AccountChain {
        state: empty_chain(account.clone(), anchor),
        account,
        keyring,
        http,
        now: now.unwrap_or_else(|| Rc::new(|| crate::support::time::now_millis().max(0) as u64)),
        rejections,
        positions: BTreeMap::new(),
        links: BTreeMap::new(),
        refused_at: None,
        held: None,
        disagreement: None,
        keys: BTreeMap::new(),
        keys_epoch: None,
    };
    chain.extend(u64::MAX).await?;
    Ok(chain)
}
impl AccountChain {
    pub fn state(&self) -> &ChainState {
        &self.state
    }
    pub fn is_member(&self) -> bool {
        self.state
            .authority()
            .is_some_and(|a| a.members.contains_key(&self.keyring.principal().id))
    }
    pub fn link_at(&self, seq: u64) -> Option<&str> {
        self.links.get(&seq).map(String::as_str)
    }

    /// Walks this device's own batch, which the service just appended at `entry.seq`, onto the
    /// verified chain without reading it back: the next seal on that base needs its link (#14476).
    /// It goes through the same checks as a served row and is taken only when it extends the
    /// verified head and verifies; otherwise the next reach reads as before.
    pub async fn accept_own(&mut self, entry: BatchEntry) {
        let head = self.state.head().map_or(0, |h| h.seq);
        if self.refused_at.is_some()
            || self.held.is_some()
            || head.checked_add(1) != Some(entry.seq)
        {
            return;
        }
        // A trial walk with its own counter: an own entry that does not verify is left to the
        // served read.
        let mut trial = RejectionCounter::default();
        let wire = SyncEntry::Batch(entry.clone());
        let AppendOutcome::Accepted { state, steps } =
            append_entries(&self.state, &[wire.wire()], &mut trial)
        else {
            return;
        };
        self.state = state;
        for step in steps {
            match step {
                ChainStep::Batch(batch) => {
                    self.positions
                        .insert(batch.seq, ChainPosition::Batch(batch));
                }
                ChainStep::Keyring { seq, .. } => {
                    self.positions.insert(seq, ChainPosition::Keyring);
                }
                ChainStep::Vetoed { seq } => {
                    self.positions.insert(seq, ChainPosition::Vetoed);
                }
            }
        }
        self.links.insert(entry.seq, entry.fields.link.clone());
    }
    async fn read_page(&mut self) -> EngineResult<usize> {
        let after = self.state.head().map_or(0, |h| h.seq);
        let rows = self.http.list_entries_after(after).await?.ok_or_else(|| {
            EngineError::Other("account sync: the entries read did not answer a list".into())
        })?;
        if rows.is_empty() {
            return Ok(0);
        }
        if let Some(disagreement) = self.disagreement.as_ref()
            && (self.now)() < disagreement.retry_at
            && rows.first().is_some_and(|row| {
                is_served_row(row)
                    && row["seq"].as_u64() == Some(disagreement.seq)
                    && *row == disagreement.entries
            })
        {
            self.held = Some(HeldPosition {
                from: disagreement.seq,
                reason: HeldReason::Inconsistent,
            });
            return Ok(rows.len());
        }
        let keys = if rows.iter().any(|r| r["kind"] == "keyring") {
            self.http.list_keys().await?.ok_or_else(|| {
                EngineError::Other("account sync: the keyring read did not answer a list".into())
            })?
        } else {
            Vec::new()
        };
        let by_seq: BTreeMap<_, _> = keys
            .iter()
            .filter_map(|r| Some((r["seq"].as_u64()?, r)))
            .collect();
        let mut entries = Vec::new();
        for row in &rows {
            let served = is_served_row(row);
            let entry = if !served {
                None
            } else if row["kind"] == "batch" {
                let mut entry = row.clone();
                entry["keyring_link"] = serde_json::Value::Null;
                Some(entry)
            } else {
                by_seq
                    .get(&row["seq"].as_u64().unwrap_or(0))
                    .filter(|full| {
                        full["digest"] == row["digest"]
                            && full["keyring_link"] == row["keyring_link"]
                    })
                    .map(|full| (**full).clone())
            };
            let Some(entry) = entry else {
                self.rejections.record(if served {
                    "keyring_mismatch"
                } else {
                    "entry_unreadable"
                });
                if let Some(seq) = row["seq"].as_u64().filter(|_| served) {
                    self.held = Some(HeldPosition {
                        from: seq,
                        reason: HeldReason::Inconsistent,
                    });
                    let key = by_seq
                        .get(&seq)
                        .map(|full| full.to_string())
                        .unwrap_or_else(|| "null".into());
                    self.remember_disagreement(seq, row, key);
                } else {
                    self.held = Some(HeldPosition {
                        from: after + entries.len() as u64 + 1,
                        reason: HeldReason::Unreadable,
                    });
                }
                break;
            };
            if self
                .disagreement
                .as_ref()
                .is_some_and(|held| entry["seq"].as_u64() == Some(held.seq))
            {
                self.disagreement = None;
            }
            entries.push(entry);
        }
        if !entries.is_empty() {
            let outcome = append_entries(&self.state, &entries, &mut self.rejections);
            let (state, steps, refused) = match outcome {
                AppendOutcome::Accepted { state, steps } => (state, steps, None),
                AppendOutcome::Rejected {
                    state,
                    steps,
                    seq,
                    reason,
                } => (state, steps, Some((seq, reason))),
            };
            for step in steps {
                match step {
                    ChainStep::Batch(batch) => {
                        self.positions
                            .insert(batch.seq, ChainPosition::Batch(batch));
                    }
                    ChainStep::Keyring { seq, .. } => {
                        self.positions.insert(seq, ChainPosition::Keyring);
                    }
                    ChainStep::Vetoed { seq } => {
                        self.positions.insert(seq, ChainPosition::Vetoed);
                    }
                }
            }
            for entry in &entries {
                if let (Some(seq), Some(link)) = (entry["seq"].as_u64(), entry["link"].as_str())
                    && seq <= state.head().map_or(0, |h| h.seq)
                {
                    self.links.insert(seq, link.into());
                }
            }
            self.state = state;
            if let Some((seq, reason)) = refused {
                self.positions.insert(seq, ChainPosition::Refused(reason));
                self.refused_at = Some(seq);
            }
        }
        Ok(rows.len())
    }

    fn remember_disagreement(&mut self, seq: u64, row: &serde_json::Value, key: String) {
        let entries = row.clone();
        let delay = self
            .disagreement
            .as_ref()
            .filter(|previous| {
                previous.seq == seq && previous.entries == entries && previous.keys == key
            })
            .map_or(DISAGREEMENT_BACKOFF_MS, |previous| {
                previous
                    .delay
                    .saturating_mul(2)
                    .min(DISAGREEMENT_BACKOFF_MAX_MS)
            });
        self.disagreement = Some(Disagreement {
            seq,
            entries,
            keys: key,
            delay,
            retry_at: (self.now)().saturating_add(delay),
        });
    }

    async fn extend(&mut self, target: u64) -> EngineResult<()> {
        self.held = None;
        loop {
            let before = self.state.head().map_or(0, |h| h.seq);
            let served = self.read_page().await?;
            let head = self.state.head().map_or(0, |h| h.seq);
            if served == 0
                || self.refused_at.is_some()
                || self.held.is_some()
                || head >= target
                || head == before
            {
                return Ok(());
            }
        }
    }
    pub async fn reach(&mut self, seq: u64) -> EngineResult<ChainPosition> {
        if self.refused_at.is_none() && self.state.head().map_or(0, |h| h.seq) < seq {
            self.extend(seq).await?;
        }
        if let Some(position) = self.positions.get(&seq) {
            return Ok(position.clone());
        }
        if let Some(at) = self.refused_at
            && seq > at
        {
            return Ok(self
                .positions
                .get(&at)
                .cloned()
                .unwrap_or(ChainPosition::Unknown));
        }
        if let Some(held) = self.held
            && seq >= held.from
        {
            return Ok(ChainPosition::Pending(held.reason));
        }
        Ok(ChainPosition::Unknown)
    }
    pub fn epoch_key(&mut self, epoch: u64) -> Option<Vec<u8>> {
        let authority = self.state.authority()?;
        if self.keys_epoch != Some(authority.epoch) {
            let wrap = committed_wrap(
                &self.state,
                authority.epoch,
                &format!("device:{}", self.keyring.principal().id),
            )?;
            let material = own_material(
                self.keyring.as_ref(),
                &self.account,
                &wrap,
                &expected_history(authority, authority.epoch),
            )?;
            self.keys.clear();
            self.keys.insert(material.epoch, material.current.to_vec());
            for older in material.history {
                self.keys.insert(older.epoch, older.key.to_vec());
            }
            self.keys_epoch = Some(authority.epoch);
        }
        self.keys.get(&epoch).cloned()
    }
}

fn is_served_row(row: &serde_json::Value) -> bool {
    row.is_object()
        && row["seq"]
            .as_u64()
            .is_some_and(|seq| seq <= 9_007_199_254_740_991)
        && (row["kind"] == "batch" || row["kind"] == "keyring")
}
