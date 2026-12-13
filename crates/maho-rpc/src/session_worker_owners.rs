use crate::{
    extension_owner::{
        BindingGeneration, ExtensionOwner, ExtensionOwnerIdentity, ExtensionOwnerWire,
        carries_extension_owner, left_with_incarnation,
    },
    session_connection_context::SessionConnectionContext,
};
use serde_json::Value;
use std::{
    collections::BTreeMap,
    sync::{Mutex, PoisonError},
};

#[derive(Default)]
struct GatesState {
    /// Each connection's current generation; forgotten when the connection leaves (senpi#4788).
    generations: BTreeMap<String, BindingGeneration>,
    issued: BTreeMap<String, Vec<ExtensionOwner>>,
}

impl GatesState {
    fn generation_of(&mut self, connection: &str) -> &BindingGeneration {
        self.generations.entry(connection.to_owned()).or_default()
    }

    fn forget(&mut self, connection: &str) {
        if let Some(generation) = self.generations.remove(connection) {
            generation.retire();
        }
    }
}

pub struct WorkerOwnerGates {
    state: Mutex<GatesState>,
}

impl Default for WorkerOwnerGates {
    fn default() -> Self {
        Self::new()
    }
}

impl WorkerOwnerGates {
    pub fn new() -> Self {
        Self {
            state: Mutex::new(GatesState::default()),
        }
    }

    pub fn capture(
        &self,
        context: &SessionConnectionContext,
        connection: Option<&str>,
        command: &Value,
    ) -> Option<ExtensionOwnerWire> {
        let connection = connection?;
        let transport = context.transport()?;
        if !carries_extension_owner(command) {
            return None;
        }
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        let mut owner = transport.capture(state.generation_of(connection)).ok()?;
        // The isolate retires a generation by replacing its session; the next request opens a new one.
        if owner.retired() {
            state.forget(connection);
            owner = transport.capture(state.generation_of(connection)).ok()?;
        }
        let entry = state.issued.entry(connection.to_owned()).or_default();
        if !entry.iter().any(|existing| {
            existing.wire().owner_id == owner.wire().owner_id
                && existing.wire().binding_generation == owner.wire().binding_generation
        }) {
            entry.push(owner.clone());
        }
        Some(owner.wire().clone())
    }

    /// `connection` left this session as transport `incarnation` (senpi#4788). Only that incarnation's gates are
    /// retired, so a late notice for a routing string since reused never reaches its successor. A retired gate is
    /// forgotten by its transport, so the connection's generation goes with it: its identity is never issued again.
    pub fn detach(
        &self,
        context: &SessionConnectionContext,
        connection: &str,
        incarnation: Option<&str>,
    ) -> Vec<ExtensionOwnerIdentity> {
        let owners = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            let Some(owners) = state.issued.remove(connection) else {
                return Vec::new();
            };
            owners
        };
        let registered = context.transport_of(connection);
        let mut kept = Vec::new();
        let mut retired = Vec::new();
        for owner in owners {
            if !owner.retired() && !left_with_incarnation(&owner, incarnation, registered.as_ref())
            {
                kept.push(owner);
            } else {
                owner.retire();
                retired.push(owner.wire().identity());
            }
        }
        // Forget a retired gate's generation, so its identity is never reissued: a late notice for that connection
        // must land on an empty record, not on the next gate. A successor gate still kept shares that generation, so
        // it stays until the successor leaves too; forgetting it would issue the successor a second gate. `detached`
        // covers the case where the caller knows the connection is gone for good.
        let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
        if !kept.is_empty() {
            state.issued.insert(connection.to_owned(), kept);
        } else if !retired.is_empty() {
            state.forget(connection);
        }
        retired
    }

    /// `connection` is gone for good (senpi#4788): forget its generation and every gate still issued for it, so a
    /// later detach notice under the same routing id counts against nobody and its generation is never reissued.
    pub fn detached(&self, connection: &str) -> Vec<ExtensionOwnerIdentity> {
        let (owners, generation) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                state.issued.remove(connection),
                state.generations.remove(connection),
            )
        };
        if let Some(generation) = &generation {
            generation.retire();
        }
        let mut retired = Vec::new();
        for owner in owners.into_iter().flatten() {
            owner.retire();
            retired.push(owner.wire().identity());
        }
        retired
    }

    pub fn retire_all(&self) -> Vec<ExtensionOwnerIdentity> {
        let (issued, generations) = {
            let mut state = self.state.lock().unwrap_or_else(PoisonError::into_inner);
            (
                std::mem::take(&mut state.issued),
                std::mem::take(&mut state.generations),
            )
        };
        for generation in generations.values() {
            generation.retire();
        }
        let mut retired = Vec::new();
        for owners in issued.into_values() {
            for owner in owners {
                owner.retire();
                retired.push(owner.wire().identity());
            }
        }
        retired
    }
}

#[derive(Default)]
pub struct IssuedWorkerOwners {
    owners: Mutex<BTreeMap<(String, String), ExtensionOwner>>,
}

impl IssuedWorkerOwners {
    pub fn adopt(&self, wire: ExtensionOwnerWire) -> ExtensionOwner {
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let key = (wire.owner_id.clone(), wire.binding_generation.clone());
        if let Some(existing) = owners.get(&key) {
            return existing.clone();
        }
        let owner = ExtensionOwner::new(wire);
        owners.insert(key, owner.clone());
        owner
    }

    pub fn retire(&self, identities: &[ExtensionOwnerIdentity]) {
        let mut owners = self
            .owners
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        for identity in identities {
            let key = (
                identity.owner_id.clone(),
                identity.binding_generation.clone(),
            );
            if let Some(owner) = owners.remove(&key) {
                owner.retire();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::extension_owner::ExtensionTransportOwner;
    use serde_json::json;
    use std::sync::Arc;

    fn context_of(registered: Arc<Mutex<ExtensionTransportOwner>>) -> SessionConnectionContext {
        SessionConnectionContext::new(Arc::new(move |_connection: &str| {
            Some(
                registered
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .clone(),
            )
        }))
    }

    // senpi rpc-owner-gate (#4788): every retired binding generation is forgotten, so a long-lived transport holds
    // only live gates.
    #[test]
    fn forgets_every_retired_binding_generation_so_a_long_lived_transport_holds_only_live_gates() {
        let transport = ExtensionTransportOwner::new();
        let context = context_of(Arc::new(Mutex::new(transport.clone())));
        let gates = WorkerOwnerGates::new();
        let request = json!({"type": "extension_request"});
        let mut generations = Vec::new();
        for _ in 0..100 {
            let wire = context.run("client", || {
                gates.capture(&context, Some("client"), &request)
            });
            generations.extend(wire.map(|wire| wire.binding_generation));
            gates.detach(&context, "client", Some(transport.owner_id()));
        }
        assert_eq!(generations.len(), 100);
        assert!(
            generations
                .iter()
                .all(|generation| transport.peek(generation).is_none())
        );
    }

    // senpi rpc-owner-gate (#4788): a late detach notice retires only the incarnation it names, never the successor
    // now registered under the reused routing id.
    #[test]
    fn retires_only_the_incarnation_a_late_detach_notice_names() {
        let first = ExtensionTransportOwner::new();
        let successor = ExtensionTransportOwner::new();
        let registered = Arc::new(Mutex::new(first.clone()));
        let context = context_of(Arc::clone(&registered));
        let gates = WorkerOwnerGates::new();
        let request = json!({"type": "extension_request"});
        let stale = context
            .run("client", || {
                gates.capture(&context, Some("client"), &request)
            })
            .expect("the first transport's gate");
        // Given: the first transport closed and the routing id now names its successor, which captured its own gate.
        first.retire();
        *registered.lock().unwrap_or_else(PoisonError::into_inner) = successor.clone();
        let live = context
            .run("client", || {
                gates.capture(&context, Some("client"), &request)
            })
            .expect("the successor's gate");
        // When: the first incarnation's detach notice arrives late.
        let retired = gates.detach(&context, "client", Some(first.owner_id()));
        // Then: only the gate that incarnation held is retired.
        assert_eq!(
            retired
                .iter()
                .map(|identity| identity.owner_id.as_str())
                .collect::<Vec<_>>(),
            [stale.owner_id.as_str()]
        );
        assert!(
            successor
                .peek(&live.binding_generation)
                .is_some_and(|gate| !gate.retired())
        );
        let retired = gates.detach(&context, "client", Some(successor.owner_id()));
        assert_eq!(
            retired
                .iter()
                .map(|identity| identity.owner_id.as_str())
                .collect::<Vec<_>>(),
            [successor.owner_id()]
        );
        // Then: the connection is forgotten outright, so a notice arriving after it is gone is ignored.
        assert!(
            gates
                .detach(&context, "client", Some(first.owner_id()))
                .is_empty()
        );
        assert!(gates.detached("client").is_empty());
    }

    // senpi rpc-owner-gate (#4788): a late detach notice for a closed incarnation leaves the successor's generation in
    // place, so the successor's next request reuses its live gate instead of being issued a second one.
    #[test]
    fn a_late_detach_notice_keeps_the_generation_a_live_successor_gate_shares() {
        let first = ExtensionTransportOwner::new();
        let successor = ExtensionTransportOwner::new();
        let registered = Arc::new(Mutex::new(first.clone()));
        let context = context_of(Arc::clone(&registered));
        let gates = WorkerOwnerGates::new();
        let request = json!({"type": "extension_request"});
        context
            .run("client", || {
                gates.capture(&context, Some("client"), &request)
            })
            .expect("the first transport's gate");
        first.retire();
        *registered.lock().unwrap_or_else(PoisonError::into_inner) = successor.clone();
        let live = context
            .run("client", || {
                gates.capture(&context, Some("client"), &request)
            })
            .expect("the successor's gate");
        gates.detach(&context, "client", Some(first.owner_id()));
        let again = context
            .run("client", || {
                gates.capture(&context, Some("client"), &request)
            })
            .expect("the successor's next gate");
        assert_eq!(again.binding_generation, live.binding_generation);
        let issued = gates
            .state
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .issued
            .get("client")
            .map(Vec::len);
        assert_eq!(issued, Some(1));
    }
}
