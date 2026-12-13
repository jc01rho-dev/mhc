//! Port of senpi mcp/modern/era-memory.ts (senpi#7857, D-36): the era detected for one connection owner.
//!
//! It lives as long as the `ServerConnection`, which is scoped to one config and credential identity, and is never
//! persisted. Only `protocol: "auto"` reads or writes it.
use crate::config_schema::ProtocolSetting;
use serde_json::Value;
use std::sync::{Arc, Mutex};

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum McpEra {
    Legacy,
    Modern(String),
}

#[derive(Debug, Default)]
pub struct McpEraMemory {
    era: Mutex<Option<McpEra>>,
}
impl McpEraMemory {
    pub fn era(&self) -> Option<McpEra> {
        self.era
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }
    pub fn remember(&self, era: McpEra) {
        *self
            .era
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(era);
    }
    pub fn forget(&self) {
        *self
            .era
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
    }
}

/// A connection's protocol setting and its owner's memory.
#[derive(Clone, Debug)]
pub struct McpEraSelection {
    pub protocol: ProtocolSetting,
    pub memory: Arc<McpEraMemory>,
}
impl McpEraSelection {
    /// The memory, when this selection may read and write it (`protocol: "auto"` only).
    pub fn remembering(&self) -> Option<&McpEraMemory> {
        (self.protocol == ProtocolSetting::Auto).then_some(self.memory.as_ref())
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpEraMode {
    /// Probe `server/discover` first.
    Auto,
    /// Start with `initialize`, no probe.
    Legacy,
    /// The 2026-07-28 revision is required.
    Modern,
}

pub fn select_era_mode(selection: &McpEraSelection) -> McpEraMode {
    match selection.protocol {
        ProtocolSetting::Legacy => McpEraMode::Legacy,
        ProtocolSetting::Modern => McpEraMode::Modern,
        ProtocolSetting::Auto => match selection.memory.era() {
            Some(McpEra::Legacy) => McpEraMode::Legacy,
            Some(McpEra::Modern(_)) => McpEraMode::Modern,
            None => McpEraMode::Auto,
        },
    }
}

/// Upstream `trackLegacyInitialize`: a legacy era is remembered once `initialize` succeeds, and dropped when it is
/// refused the way a modern-only server refuses it: method-not-found, an error naming supported versions, or an
/// HTTP 404/405.
pub fn track_legacy_initialize(memory: &McpEraMemory, cause: Option<&Value>, succeeded: bool) {
    if succeeded {
        memory.remember(McpEra::Legacy);
        return;
    }
    let Some(cause) = cause else {
        return;
    };
    let code = cause.get("code").and_then(Value::as_i64);
    let status = cause.get("status").and_then(Value::as_u64);
    let supported = cause
        .get("data")
        .and_then(|data| data.get("supported"))
        .is_some_and(Value::is_array);
    if code == Some(-32601) || supported || matches!(status, Some(404 | 405)) {
        memory.forget();
    }
}
