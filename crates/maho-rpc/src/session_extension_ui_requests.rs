use serde_json::{Value, json};
use std::collections::HashMap;
use tokio::sync::oneshot;

#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("Extension UI request cancelled: session closed")]
pub struct SessionClosed;
pub type UiRequestResult = Result<Value, SessionClosed>;

/// A dialog appearing or ending (senpi `UiRequestChange`): what dialog observers are told.
#[derive(Clone, Debug, PartialEq)]
pub enum UiRequestChange {
    /// `ui_request_pending { uiRequestId, method, request }`: a request with a frame was registered.
    Pending {
        ui_request_id: String,
        method: Value,
        request: Value,
    },
    /// `ui_request_settled { uiRequestId, disposition }`, disposition `answered` or `cancelled`.
    Settled {
        ui_request_id: String,
        disposition: &'static str,
    },
}

impl UiRequestChange {
    /// The wire record, without the `sessionId` the writer adds (senpi `RpcUiRequestEvent`).
    pub fn record(&self) -> Value {
        match self {
            Self::Pending {
                ui_request_id,
                method,
                request,
            } => {
                json!({"type":"ui_request_pending","uiRequestId":ui_request_id,"method":method,"request":request})
            }
            Self::Settled {
                ui_request_id,
                disposition,
            } => {
                json!({"type":"ui_request_settled","uiRequestId":ui_request_id,"disposition":disposition})
            }
        }
    }
}

pub type UiRequestChanged = Box<dyn Fn(Option<UiRequestChange>) + Send + Sync>;

#[derive(Default)]
pub struct SessionExtensionUiRequests {
    grant_connections: HashMap<String, Option<String>>,
    pending: HashMap<String, oneshot::Sender<UiRequestResult>>,
    frames: HashMap<String, Value>,
    order: Vec<String>,
    changed: Option<UiRequestChanged>,
}

impl SessionExtensionUiRequests {
    /// A request set that reports every change (senpi `new SessionExtensionUiRequests(changed)`).
    pub fn with_changed(changed: UiRequestChanged) -> Self {
        Self {
            changed: Some(changed),
            ..Self::default()
        }
    }

    /// Installs the change listener after construction (a hosted session's binding learns its routing id late).
    pub fn set_changed(&mut self, changed: UiRequestChanged) {
        self.changed = Some(changed);
    }
    fn notify(&self, change: Option<UiRequestChange>) {
        if let Some(changed) = &self.changed {
            changed(change);
        }
    }

    pub fn set(&mut self, id: String, request: oneshot::Sender<UiRequestResult>) {
        self.pending.insert(id, request);
        self.notify(None);
    }

    /// Registers a request together with the frame a late attacher needs replayed (senpi `set(id, {frame})`).
    pub fn set_with_frame(
        &mut self,
        id: String,
        request: oneshot::Sender<UiRequestResult>,
        frame: Value,
    ) {
        self.frames.insert(id.clone(), frame.clone());
        self.order.push(id.clone());
        self.pending.insert(id.clone(), request);
        self.notify(Some(UiRequestChange::Pending {
            ui_request_id: id,
            method: frame.get("method").cloned().unwrap_or(Value::Null),
            request: frame,
        }));
    }

    /// The frames of pending requests that carry one, in insertion order.
    pub fn snapshot(&self) -> Vec<Value> {
        self.order
            .iter()
            .filter(|id| self.pending.contains_key(*id))
            .filter_map(|id| self.frames.get(id).cloned())
            .collect()
    }

    /// Whether this table still holds `id` (senpi `SessionExtensionUiRequests.has`): the session index asks every
    /// binding this to find the table an answer belongs to.
    pub fn has(&self, id: &str) -> bool {
        self.pending.contains_key(id)
    }

    pub fn bind_grant(&mut self, id: &str, connection: Option<String>) {
        self.grant_connections.insert(id.into(), connection);
    }

    pub fn grant_authorized(&self, id: &str, connection: Option<&str>, capable: bool) -> bool {
        self.grant_connections
            .get(id)
            .is_none_or(|owner| owner.as_deref() == connection && capable)
    }

    pub fn has_grant(&self, id: &str) -> bool {
        self.grant_connections.contains_key(id)
    }

    pub fn grant_connection(&self, id: &str) -> Option<Option<&str>> {
        self.grant_connections.get(id).map(|c| c.as_deref())
    }

    pub fn pending_count(&self) -> usize {
        self.pending.len()
    }

    pub fn is_empty(&self) -> bool {
        self.pending.is_empty()
    }

    pub fn cancel_grants_for(&mut self, connection: &str) {
        let ids = self
            .grant_connections
            .iter()
            .filter(|(_, owner)| owner.as_deref() == Some(connection))
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.resolve(json!({"id": id, "cancelled": true}));
        }
    }

    /// Cancels all grant requests that have no socket connection assigned (classic RPC mode).
    pub fn cancel_grants_for_classic(&mut self) {
        let ids = self
            .grant_connections
            .iter()
            .filter(|(_, owner)| owner.is_none())
            .map(|(id, _)| id.clone())
            .collect::<Vec<_>>();
        for id in ids {
            self.resolve(json!({"id": id, "cancelled": true}));
        }
    }

    fn forget(&mut self, id: &str) {
        self.grant_connections.remove(id);
        self.frames.remove(id);
        self.order.retain(|entry| entry != id);
    }

    /// Drops a request; only one that existed notifies (settled `cancelled`).
    pub fn delete(&mut self, id: &str) {
        let existed = self.pending.remove(id).is_some();
        self.forget(id);
        if existed {
            self.notify(Some(UiRequestChange::Settled {
                ui_request_id: id.into(),
                disposition: "cancelled",
            }));
        }
    }

    pub fn resolve(&mut self, response: Value) -> bool {
        let Some(id) = response.get("id").and_then(Value::as_str) else {
            return false;
        };
        let Some(request) = self.pending.remove(id) else {
            return false;
        };
        let id = id.to_owned();
        self.forget(&id);
        let disposition = if response.get("cancelled").is_some() {
            "cancelled"
        } else {
            "answered"
        };
        self.notify(Some(UiRequestChange::Settled {
            ui_request_id: id,
            disposition,
        }));
        match request.send(Ok(response)) {
            Ok(()) | Err(_) => true,
        }
    }

    /// Settles every pending request as cancelled, one `ui_request_settled` each, never silently.
    pub fn cancel_all(&mut self) {
        for id in self.pending_ids() {
            let Some(request) = self.pending.remove(&id) else {
                continue;
            };
            self.forget(&id);
            self.notify(Some(UiRequestChange::Settled {
                ui_request_id: id.clone(),
                disposition: "cancelled",
            }));
            match request.send(Ok(
                json!({"type":"extension_ui_response","id":id,"cancelled":true}),
            )) {
                Ok(()) | Err(_) => {}
            }
        }
        self.grant_connections.clear();
    }

    pub fn close(&mut self) {
        for id in self.pending_ids() {
            let Some(request) = self.pending.remove(&id) else {
                continue;
            };
            self.forget(&id);
            self.notify(Some(UiRequestChange::Settled {
                ui_request_id: id,
                disposition: "cancelled",
            }));
            match request.send(Err(SessionClosed)) {
                Ok(()) | Err(_) => {}
            }
        }
        self.grant_connections.clear();
    }

    /// Pending ids, framed ones in insertion order first.
    fn pending_ids(&self) -> Vec<String> {
        let mut ids: Vec<String> = self
            .order
            .iter()
            .filter(|id| self.pending.contains_key(*id))
            .cloned()
            .collect();
        let unframed: Vec<String> = self
            .pending
            .keys()
            .filter(|id| !ids.contains(id))
            .cloned()
            .collect();
        ids.extend(unframed);
        ids
    }
}

/// One connection's pending-dialog table (senpi `DialogBinding.dialogs`).
pub type DialogTable = std::sync::Arc<std::sync::Mutex<SessionExtensionUiRequests>>;

/// The dialog tables bound to one session (senpi `SessionDialogRequests`): every connection of a session
/// registers its table here, so a dialog any of them raised stays visible and answerable through the others.
/// Upstream's `DialogBinding.grantRequests` needs no second field here: [`SessionExtensionUiRequests`] already
/// owns the grant routing of the binding that raised the request.
#[derive(Default)]
pub struct SessionDialogRequests {
    bindings: Vec<DialogTable>,
}

impl SessionDialogRequests {
    /// Adds one binding's table; the caller's [`DialogBindingRegistration`] removes it again.
    /// Registering the same table twice keeps one entry, like the `Set<DialogBinding>` it mirrors.
    pub fn register(&mut self, dialogs: DialogTable) {
        if !self
            .bindings
            .iter()
            .any(|binding| std::sync::Arc::ptr_eq(binding, &dialogs))
        {
            self.bindings.push(dialogs);
        }
    }

    /// The live dialog frames of every binding, in registration order (senpi `snapshot`).
    pub fn snapshot(&self) -> Vec<Value> {
        let bindings = self.bindings.clone();
        bindings
            .iter()
            .flat_map(|dialogs| {
                dialogs
                    .lock()
                    .unwrap_or_else(std::sync::PoisonError::into_inner)
                    .snapshot()
            })
            .collect()
    }

    /// The table holding `id`, if any (senpi `find`).
    pub fn find(&self, id: &str) -> Option<DialogTable> {
        let bindings = self.bindings.clone();
        bindings.into_iter().find(|dialogs| {
            dialogs
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .has(id)
        })
    }

    /// Drops every binding of this session.
    pub fn forget(&mut self) {
        self.bindings.clear();
    }

    /// Whether no connection of this session is bound any more.
    pub fn is_empty(&self) -> bool {
        self.bindings.is_empty()
    }

    /// Removes one table; `true` when nothing is bound any more.
    fn remove(&mut self, dialogs: &DialogTable) -> bool {
        self.bindings
            .retain(|binding| !std::sync::Arc::ptr_eq(binding, dialogs));
        self.bindings.is_empty()
    }
}

fn dialog_indexes() -> &'static std::sync::Mutex<
    HashMap<String, std::sync::Arc<std::sync::Mutex<SessionDialogRequests>>>,
> {
    static INDEXES: std::sync::OnceLock<
        std::sync::Mutex<HashMap<String, std::sync::Arc<std::sync::Mutex<SessionDialogRequests>>>>,
    > = std::sync::OnceLock::new();
    INDEXES.get_or_init(Default::default)
}

/// The dialog index of one session (senpi `sessionDialogRequests`, a `WeakMap` keyed by session): keyed by
/// session id here, like [`crate::ui_answer_ledger::session_ui_answer_ledger`], and dropped again once its last
/// binding leaves.
pub fn session_dialog_requests(
    session_id: &str,
) -> std::sync::Arc<std::sync::Mutex<SessionDialogRequests>> {
    dialog_indexes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .entry(session_id.to_owned())
        .or_default()
        .clone()
}

/// Registers one connection's dialog table on its session (senpi `registerSessionDialogBinding`).
pub fn register_session_dialog_binding(
    session_id: &str,
    dialogs: DialogTable,
) -> DialogBindingRegistration {
    session_dialog_requests(session_id)
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .register(dialogs.clone());
    DialogBindingRegistration {
        session_id: session_id.to_owned(),
        dialogs,
    }
}

/// Every live dialog frame of one session, across its bindings (senpi `get_state`'s `pendingDialogs`).
/// A session with no bound connection answers `[]` and gets no index entry of its own.
pub fn session_pending_dialogs(session_id: &str) -> Vec<Value> {
    let index = dialog_indexes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(session_id)
        .cloned();
    let Some(index) = index else {
        return Vec::new();
    };
    index
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .snapshot()
}

/// The binding whose table holds `id` (senpi `sessionDialogRequests.get(session)?.find(id)`).
pub fn session_dialog_owner(session_id: &str, id: &str) -> Option<DialogTable> {
    let index = dialog_indexes()
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .get(session_id)
        .cloned()?;
    index
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
        .find(id)
}

/// One binding's registration on its session (senpi's `unregisterDialogBinding`): dropping it leaves the index.
pub struct DialogBindingRegistration {
    session_id: String,
    dialogs: DialogTable,
}

impl Drop for DialogBindingRegistration {
    fn drop(&mut self) {
        let mut indexes = dialog_indexes()
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let empty = {
            let Some(index) = indexes.get(&self.session_id) else {
                return;
            };
            index
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .remove(&self.dialogs)
        };
        if empty {
            indexes.remove(&self.session_id);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn response_resolves_only_matching_session_request() {
        let mut first = SessionExtensionUiRequests::default();
        let mut second = SessionExtensionUiRequests::default();
        let (sender, receiver) = oneshot::channel();
        first.set("id".into(), sender);
        let response = json!({"type":"extension_ui_response","id":"id","value":"ok"});
        assert!(!second.resolve(response.clone()));
        assert!(first.resolve(response.clone()));
        assert_eq!(receiver.await.unwrap().unwrap(), response);
    }

    #[tokio::test]
    async fn cancellation_resolves_all_requests_with_cancelled_records() {
        let mut requests = SessionExtensionUiRequests::default();
        let (sender, receiver) = oneshot::channel();
        requests.set("id".into(), sender);
        requests.cancel_all();
        assert_eq!(
            receiver.await.unwrap().unwrap(),
            json!({"type":"extension_ui_response","id":"id","cancelled":true})
        );
        assert!(!requests.resolve(json!({"id":"id"})));
    }

    #[tokio::test]
    async fn session_close_rejects_pending_request() {
        let mut requests = SessionExtensionUiRequests::default();
        let (sender, receiver) = oneshot::channel();
        requests.set("id".into(), sender);
        requests.close();
        assert_eq!(receiver.await.unwrap(), Err(SessionClosed));
    }

    #[test]
    fn changes_report_pending_and_each_settlement() {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut requests = SessionExtensionUiRequests::with_changed(Box::new(move |change| {
            sink.lock()
                .unwrap()
                .push(change.map(|change| change.record()));
        }));
        let (a, _a) = oneshot::channel();
        let (b, _b) = oneshot::channel();
        requests.set_with_frame("a".into(), a, json!({"id":"a","method":"select"}));
        requests.set_with_frame("b".into(), b, json!({"id":"b","method":"confirm"}));
        assert!(requests.resolve(json!({"id":"a","value":"x"})));
        requests.delete("missing");
        requests.cancel_all();
        let seen = seen.lock().unwrap().clone();
        assert_eq!(
            seen,
            vec![
                Some(
                    json!({"type":"ui_request_pending","uiRequestId":"a","method":"select","request":{"id":"a","method":"select"}})
                ),
                Some(
                    json!({"type":"ui_request_pending","uiRequestId":"b","method":"confirm","request":{"id":"b","method":"confirm"}})
                ),
                Some(
                    json!({"type":"ui_request_settled","uiRequestId":"a","disposition":"answered"})
                ),
                Some(
                    json!({"type":"ui_request_settled","uiRequestId":"b","disposition":"cancelled"})
                ),
            ]
        );
    }

    #[test]
    fn deleted_request_is_not_resolved() {
        let mut requests = SessionExtensionUiRequests::default();
        let (sender, _receiver) = oneshot::channel();
        requests.set("id".into(), sender);
        requests.delete("id");
        assert!(!requests.resolve(json!({"id":"id"})));
    }

    // senpi#5420 (the first RPC answer wins): the first answer settles a dialog once; a competing answer and a later
    // cancel settle nothing. The request set is one `&mut` value behind the connection's lock, so an answer cannot
    // overlap another's admission in this port; this pins the outcome upstream's race tests assert.
    #[tokio::test]
    async fn the_first_answer_settles_a_dialog_once_and_a_competing_answer_or_cancel_settles_nothing()
     {
        let seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
        let sink = seen.clone();
        let mut requests = SessionExtensionUiRequests::with_changed(Box::new(move |change| {
            sink.lock()
                .unwrap()
                .push(change.map(|change| change.record()));
        }));
        let (sender, receiver) = oneshot::channel();
        requests.set_with_frame("ask".into(), sender, json!({"id":"ask","method":"input"}));
        let winner = json!({"type":"extension_ui_response","id":"ask","value":"winner"});
        assert!(requests.resolve(winner.clone()));
        assert!(
            !requests
                .resolve(json!({"type":"extension_ui_response","id":"ask","value":"competing"}))
        );
        assert!(
            !requests.resolve(json!({"type":"extension_ui_response","id":"ask","cancelled":true}))
        );
        requests.cancel_all();
        assert_eq!(receiver.await.unwrap().unwrap(), winner);
        let settled = seen
            .lock()
            .unwrap()
            .iter()
            .flatten()
            .filter(|record| record["type"] == "ui_request_settled")
            .count();
        assert_eq!(settled, 1);
    }

    #[test]
    fn snapshot_lists_pending_frames_in_insertion_order() {
        let mut requests = SessionExtensionUiRequests::default();
        let (first, _first_rx) = oneshot::channel();
        let (second, _second_rx) = oneshot::channel();
        let (bare, _bare_rx) = oneshot::channel();
        requests.set_with_frame("a".into(), first, json!({"id":"a"}));
        requests.set("b".into(), bare);
        requests.set_with_frame("c".into(), second, json!({"id":"c"}));
        assert_eq!(
            requests.snapshot(),
            vec![json!({"id":"a"}), json!({"id":"c"})]
        );
        requests.delete("a");
        assert_eq!(requests.snapshot(), vec![json!({"id":"c"})]);
        assert!(requests.resolve(json!({"id":"c"})));
        assert!(requests.snapshot().is_empty());
    }

    #[test]
    fn a_registered_binding_is_listed_and_findable_by_request_id() {
        let mut requests = SessionExtensionUiRequests::default();
        let (sender, _receiver) = oneshot::channel();
        requests.set_with_frame(
            "held".into(),
            sender,
            json!({"id":"held","method":"confirm"}),
        );
        assert!(requests.has("held"));
        assert!(!requests.has("absent"));
        let dialogs: DialogTable = std::sync::Arc::new(std::sync::Mutex::new(requests));
        let registration = register_session_dialog_binding("session-index-list", dialogs.clone());
        assert_eq!(
            session_pending_dialogs("session-index-list"),
            vec![json!({"id":"held","method":"confirm"})]
        );
        assert!(
            session_dialog_owner("session-index-list", "held")
                .is_some_and(|owner| std::sync::Arc::ptr_eq(&owner, &dialogs))
        );
        assert!(session_dialog_owner("session-index-list", "absent").is_none());
        drop(registration);
    }

    #[test]
    fn an_unregistered_binding_disappears_from_the_snapshot() {
        let first: DialogTable = Default::default();
        let second: DialogTable = Default::default();
        for (dialogs, id) in [(&first, "one"), (&second, "two")] {
            let (sender, _receiver) = oneshot::channel();
            dialogs
                .lock()
                .unwrap()
                .set_with_frame(id.into(), sender, json!({"id":id}));
        }
        let first_registration =
            register_session_dialog_binding("session-index-drop", first.clone());
        let second_registration =
            register_session_dialog_binding("session-index-drop", second.clone());
        assert_eq!(
            session_pending_dialogs("session-index-drop"),
            vec![json!({"id":"one"}), json!({"id":"two"})]
        );
        // A binding that leaves takes its own dialogs out of the session, never another's.
        drop(first_registration);
        assert_eq!(
            session_pending_dialogs("session-index-drop"),
            vec![json!({"id":"two"})]
        );
        assert!(session_dialog_owner("session-index-drop", "one").is_none());
        drop(second_registration);
        assert!(session_pending_dialogs("session-index-drop").is_empty());
    }

    #[test]
    fn registering_a_binding_twice_keeps_one_entry_when_the_first_registration_ends() {
        let dialogs: DialogTable = Default::default();
        let (sender, _receiver) = oneshot::channel();
        dialogs
            .lock()
            .unwrap()
            .set_with_frame("reloaded".into(), sender, json!({"id":"reloaded"}));
        let first_registration =
            register_session_dialog_binding("session-index-reload", dialogs.clone());
        // A rebind to the same session registers again before the previous registration is dropped.
        let second_registration =
            register_session_dialog_binding("session-index-reload", dialogs.clone());
        drop(first_registration);
        assert_eq!(
            session_pending_dialogs("session-index-reload"),
            vec![json!({"id":"reloaded"})]
        );
        drop(second_registration);
        assert!(session_pending_dialogs("session-index-reload").is_empty());
    }

    #[tokio::test]
    async fn grant_authorization_and_cancellation() {
        let mut requests = SessionExtensionUiRequests::default();
        let (tx1, rx1) = oneshot::channel();
        let (tx2, rx2) = oneshot::channel();
        let (tx3, rx3) = oneshot::channel();

        requests.set("grant-c1".into(), tx1);
        requests.bind_grant("grant-c1", Some("conn-1".into()));

        requests.set("grant-c2".into(), tx2);
        requests.bind_grant("grant-c2", Some("conn-2".into()));

        requests.set("normal-req".into(), tx3);

        // Untracked request is authorized regardless of connection
        assert!(requests.grant_authorized("normal-req", None, false));
        assert!(requests.grant_authorized("normal-req", Some("conn-1"), false));

        // Tracked request requires matching connection AND capability
        assert!(!requests.grant_authorized("grant-c1", Some("conn-1"), false)); // not capable
        assert!(!requests.grant_authorized("grant-c1", Some("conn-2"), true)); // wrong connection
        assert!(!requests.grant_authorized("grant-c1", None, true)); // no connection
        assert!(requests.grant_authorized("grant-c1", Some("conn-1"), true)); // authorized!

        // Cancel grants for conn-1 only cancels grant-c1
        requests.cancel_grants_for("conn-1");
        let res1 = rx1.await.unwrap().unwrap();
        assert_eq!(res1["id"], "grant-c1");
        assert_eq!(res1["cancelled"], true);

        // grant-c2 and normal-req are still pending
        assert_eq!(requests.pending_count(), 2);
        assert!(!requests.has_grant("grant-c1"));
        assert!(requests.has_grant("grant-c2"));

        // Clean up remaining
        requests.resolve(json!({"id": "grant-c2", "value": "approved"}));
        let res2 = rx2.await.unwrap().unwrap();
        assert_eq!(res2["value"], "approved");

        requests.resolve(json!({"id": "normal-req", "value": "done"}));
        let res3 = rx3.await.unwrap().unwrap();
        assert_eq!(res3["value"], "done");
    }

    #[tokio::test]
    async fn cancel_grants_for_classic_mode() {
        let mut requests = SessionExtensionUiRequests::default();
        let (tx_classic, rx_classic) = oneshot::channel();
        let (tx_socket, rx_socket) = oneshot::channel();
        let (tx_normal, _rx_normal) = oneshot::channel();

        requests.set("grant-classic".into(), tx_classic);
        requests.bind_grant("grant-classic", None); // classic mode: None connection

        requests.set("grant-socket".into(), tx_socket);
        requests.bind_grant("grant-socket", Some("socket-1".into()));

        requests.set("normal-dialog".into(), tx_normal); // non-grant dialog

        // Authorized checks for classic
        assert!(requests.grant_authorized("grant-classic", None, true));
        assert!(!requests.grant_authorized("grant-classic", None, false));
        assert!(!requests.grant_authorized("grant-classic", Some("socket-1"), true));

        // cancel_grants_for_classic only cancels classic grants (None owner)
        // Leaving non-grants and socket-assigned grants completely alone
        requests.cancel_grants_for_classic();
        let res_classic = rx_classic.await.unwrap().unwrap();
        assert_eq!(res_classic["id"], "grant-classic");
        assert_eq!(res_classic["cancelled"], true);

        // socket grant and normal dialog remain pending
        assert!(requests.has_grant("grant-socket"));
        assert!(!requests.has_grant("normal-dialog"));
        assert_eq!(requests.pending_count(), 2);

        requests.close();
        assert_eq!(rx_socket.await.unwrap(), Err(SessionClosed));
        assert!(requests.is_empty());
    }
}
