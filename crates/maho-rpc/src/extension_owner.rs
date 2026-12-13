use maho_ai::utils::abort::{AbortController, AbortSignal};
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::{
    collections::{BTreeMap, HashSet},
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicI32, Ordering},
    },
};
use uuid::Uuid;

#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExtensionOwnerIdentity {
    pub owner_id: String,
    pub binding_generation: String,
}

#[derive(Debug, Clone)]
pub struct ExtensionOwnerWire {
    pub owner_id: String,
    pub binding_generation: String,
    pub retirement: Arc<AtomicI32>,
}

impl ExtensionOwnerWire {
    pub fn identity(&self) -> ExtensionOwnerIdentity {
        ExtensionOwnerIdentity {
            owner_id: self.owner_id.clone(),
            binding_generation: self.binding_generation.clone(),
        }
    }
}

pub fn carries_extension_owner(command: &Value) -> bool {
    let kind = command
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    kind == "extension_request" || kind.starts_with("eval_cells.")
}

/// One binding generation, current until its owner rotates it (senpi#4788). A retired generation is never current
/// again: a capture for it is refused, so its gates are forgotten outright instead of being remembered to block a
/// revival.
#[derive(Debug)]
pub struct BindingGeneration {
    id: String,
    retired: AtomicBool,
}

impl Default for BindingGeneration {
    fn default() -> Self {
        Self::new()
    }
}

impl BindingGeneration {
    pub fn new() -> Self {
        Self {
            id: Uuid::new_v4().to_string(),
            retired: AtomicBool::new(false),
        }
    }

    pub fn id(&self) -> &str {
        &self.id
    }

    pub fn retired(&self) -> bool {
        self.retired.load(Ordering::SeqCst)
    }

    pub fn retire(&self) {
        self.retired.store(true, Ordering::SeqCst);
    }
}

/// Whether a detach notice for `incarnation` (the transport owner that left) reaches `owner` (senpi#4788). A notice
/// that names no incarnation never reaches the transport now registered under the routing id: only a successor can be
/// there.
pub fn left_with_incarnation(
    owner: &ExtensionOwner,
    incarnation: Option<&str>,
    registered: Option<&ExtensionTransportOwner>,
) -> bool {
    match incarnation {
        Some(incarnation) => owner.wire.owner_id == incarnation,
        None => registered.is_none_or(|registered| owner.wire.owner_id != registered.owner_id()),
    }
}

#[derive(Clone)]
pub struct ExtensionRpcRequestContext {
    owner_id: String,
    disconnect_signal: AbortSignal,
    state: Arc<AtomicI32>,
}

impl ExtensionRpcRequestContext {
    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    pub fn disconnect_signal(&self) -> &AbortSignal {
        &self.disconnect_signal
    }

    pub fn admit<T>(&self, dispatch: impl FnOnce() -> T) -> Result<T, &'static str> {
        if self.state.load(Ordering::SeqCst) != 0 {
            return Err("RPC owner retired");
        }
        Ok(dispatch())
    }
}

/// Runs once, when the gate it belongs to retires: the transport that minted the gate forgets it (senpi#4788).
type RetireHook = Arc<Mutex<Option<Box<dyn FnOnce() + Send>>>>;

#[derive(Clone)]
pub struct ExtensionOwner {
    state: Arc<AtomicI32>,
    cancellation: AbortController,
    context: ExtensionRpcRequestContext,
    wire: ExtensionOwnerWire,
    on_retire: RetireHook,
}

impl ExtensionOwner {
    pub fn new(wire: ExtensionOwnerWire) -> Self {
        Self::with_retire_hook(wire, None)
    }

    fn with_retire_hook(
        wire: ExtensionOwnerWire,
        on_retire: Option<Box<dyn FnOnce() + Send>>,
    ) -> Self {
        let cancellation = AbortController::new();
        let state = wire.retirement.clone();
        let context = ExtensionRpcRequestContext {
            owner_id: wire.owner_id.clone(),
            disconnect_signal: cancellation.signal(),
            state: state.clone(),
        };
        Self {
            state,
            cancellation,
            context,
            wire,
            on_retire: Arc::new(Mutex::new(on_retire)),
        }
    }

    pub fn context(&self) -> &ExtensionRpcRequestContext {
        &self.context
    }

    pub fn wire(&self) -> &ExtensionOwnerWire {
        &self.wire
    }

    pub fn retired(&self) -> bool {
        self.state.load(Ordering::SeqCst) != 0
    }

    pub fn retire(&self) {
        self.state.store(1, Ordering::SeqCst);
        self.cancellation.abort(None);
        let on_retire = self
            .on_retire
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take();
        if let Some(on_retire) = on_retire {
            on_retire();
        }
    }
}

struct TransportState {
    bindings: BTreeMap<String, ExtensionOwner>,
    closed: bool,
}

#[derive(Clone)]
pub struct ExtensionTransportOwner {
    owner_id: String,
    state: Arc<Mutex<TransportState>>,
}

impl Default for ExtensionTransportOwner {
    fn default() -> Self {
        Self::new()
    }
}

impl ExtensionTransportOwner {
    pub fn new() -> Self {
        Self {
            owner_id: Uuid::new_v4().to_string(),
            state: Arc::new(Mutex::new(TransportState {
                bindings: BTreeMap::new(),
                closed: false,
            })),
        }
    }

    pub fn owner_id(&self) -> &str {
        &self.owner_id
    }

    pub fn retired(&self) -> bool {
        self.state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .closed
    }

    /// The live gate for a current generation, minted on first use. A retired gate is forgotten the moment it
    /// retires, so the map holds live gates only (senpi#4788); a capture for a generation that is no longer current
    /// is refused.
    pub fn capture(&self, generation: &BindingGeneration) -> Result<ExtensionOwner, &'static str> {
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if state.closed {
            return Err("RPC transport retired");
        }
        if generation.retired() {
            return Err("RPC binding generation retired");
        }
        if let Some(existing) = state.bindings.get(generation.id()) {
            return Ok(existing.clone());
        }
        let retirement = Arc::new(AtomicI32::new(0));
        // Weak: the map holds the gate, and the gate's hook must not hold the map.
        let transport = Arc::downgrade(&self.state);
        let key = generation.id().to_owned();
        let minted = Arc::clone(&retirement);
        let forget = move || {
            let Some(transport) = transport.upgrade() else {
                return;
            };
            let mut transport = transport.lock().unwrap_or_else(PoisonError::into_inner);
            if transport
                .bindings
                .get(&key)
                .is_some_and(|gate| Arc::ptr_eq(&gate.state, &minted))
            {
                transport.bindings.remove(&key);
            }
        };
        let owner = ExtensionOwner::with_retire_hook(
            ExtensionOwnerWire {
                owner_id: self.owner_id.clone(),
                binding_generation: generation.id().to_owned(),
                retirement,
            },
            Some(Box::new(forget)),
        );
        state
            .bindings
            .insert(generation.id().to_owned(), owner.clone());
        Ok(owner)
    }

    pub fn peek(&self, binding_generation: &str) -> Option<ExtensionOwner> {
        let state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if state.closed {
            None
        } else {
            state.bindings.get(binding_generation).cloned()
        }
    }

    pub fn retire(&self) {
        let owners: Vec<ExtensionOwner> = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            state.closed = true;
            std::mem::take(&mut state.bindings).into_values().collect()
        };
        for owner in owners {
            owner.retire();
        }
    }
}

struct LifetimeState {
    generation: BindingGeneration,
    captures: Vec<ExtensionOwner>,
    seen: HashSet<(String, String)>,
}

pub struct ExtensionOwnerLifetime {
    classic: Option<ExtensionTransportOwner>,
    state: Mutex<LifetimeState>,
    source: Option<Arc<dyn Fn() -> Option<ExtensionOwner> + Send + Sync>>,
    on_retire_binding: Option<Arc<dyn Fn() + Send + Sync>>,
}

impl ExtensionOwnerLifetime {
    pub fn new(
        is_classic: bool,
        source: Option<Arc<dyn Fn() -> Option<ExtensionOwner> + Send + Sync>>,
        on_retire_binding: Option<Arc<dyn Fn() + Send + Sync>>,
    ) -> Self {
        let classic = (is_classic && source.is_none()).then(ExtensionTransportOwner::new);
        Self {
            classic,
            state: Mutex::new(LifetimeState {
                generation: BindingGeneration::new(),
                captures: Vec::new(),
                seen: HashSet::new(),
            }),
            source,
            on_retire_binding,
        }
    }

    pub fn capture(&self) -> Option<ExtensionOwner> {
        let mut state = self
            .state
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let owner = match &self.source {
            Some(source) => source(),
            None => self
                .classic
                .as_ref()
                .and_then(|classic| classic.capture(&state.generation).ok()),
        };
        if let Some(owner) = &owner {
            let key = (
                owner.wire.owner_id.clone(),
                owner.wire.binding_generation.clone(),
            );
            if state.seen.insert(key) {
                state.captures.push(owner.clone());
            }
        }
        owner
    }

    pub fn retire_binding(&self) {
        let (captures, had_captures) = {
            let mut state = self
                .state
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            let had = !state.captures.is_empty();
            state.generation.retire();
            state.generation = BindingGeneration::new();
            state.seen.clear();
            (std::mem::take(&mut state.captures), had)
        };
        for owner in captures {
            owner.retire();
        }
        if had_captures && let Some(hook) = &self.on_retire_binding {
            hook();
        }
    }

    pub fn dispose(&self) {
        self.retire_binding();
        if let Some(classic) = &self.classic {
            classic.retire();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn carries_extension_owner_matches_only_extension_requests_and_eval_cells() {
        assert!(carries_extension_owner(
            &json!({"type": "extension_request"})
        ));
        assert!(carries_extension_owner(&json!({"type": "eval_cells.list"})));
        assert!(!carries_extension_owner(&json!({"type": "get_state"})));
    }

    #[test]
    fn owner_gate_admits_until_retired_and_aborts_disconnect_signal() {
        let transport = ExtensionTransportOwner::new();
        let owner = transport
            .capture(&BindingGeneration::new())
            .expect("captured");
        assert!(!owner.retired());
        assert!(!owner.context().disconnect_signal().aborted());
        assert_eq!(owner.context().admit(|| 42), Ok(42));

        owner.retire();
        assert!(owner.retired());
        assert!(owner.context().disconnect_signal().aborted());
        assert_eq!(owner.context().admit(|| 42), Err("RPC owner retired"));
    }

    // senpi rpc-owner-gate: distinct generations get distinct gates of one transport incarnation, and a rotated-away
    // generation is forgotten and refused rather than revived (senpi#4788).
    #[test]
    fn keeps_distinct_binding_gates_while_preserving_the_transport_incarnation() {
        let transport = ExtensionTransportOwner::new();
        let generation_a = BindingGeneration::new();
        let generation_b = BindingGeneration::new();
        let a = transport.capture(&generation_a).expect("gate a");
        let b = transport.capture(&generation_b).expect("gate b");
        assert_eq!(a.context().owner_id(), b.context().owner_id());
        let again = transport.capture(&generation_a).expect("gate a again");
        assert!(Arc::ptr_eq(&again.wire().retirement, &a.wire().retirement));

        generation_a.retire();
        a.retire();
        assert_eq!(a.context().admit(|| 1), Err("RPC owner retired"));
        assert_eq!(b.context().admit(|| 2), Ok(2));
        assert!(transport.peek(&a.wire().binding_generation).is_none());
        assert_eq!(
            transport.capture(&generation_a).err(),
            Some("RPC binding generation retired")
        );

        transport.retire();
        assert_eq!(b.context().admit(|| 4), Err("RPC owner retired"));
        assert!(transport.capture(&BindingGeneration::new()).is_err());
    }
}
