//! A child session's outside send told up its chain of openers (#15221 row 25), hop by hop.
//!
//! Upstream counterpart: `thread/subsession-notice.ts`. A device walks the openers its own store knows
//! and sends each one notice, keyed `subsession-notice:<delivery_id>`, with the `notice` marker in the
//! envelope header. It stops at the first opener held on another device; that device continues when the
//! notice arrives there (`forward_admitted_notice`). A session marks each notice it passed on, so a repeat
//! or a cycle of openers ends; a mark whose send failed is taken back. Code reads the notice marker only (the
//! row's envelope, rendered as the header's `notice=`); the English text is for the model.

use std::collections::BTreeSet;
use std::sync::Arc;

use crate::thread::adapter::BoxFuture;
use crate::thread::provenance::{delivery_body_of, delivery_notice_of};
use crate::thread::store_api::GatewayStoreApi;

/// An outside send an outbound session op committed (`{ delivery_id, destination }`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OutsideSend {
    pub delivery_id: String,
    pub child: String,
    pub destination: String,
}

/// One notice send: `from` is the session the notice is sent as, `address` the target itself on this
/// device or `<device>/<target>` on another.
pub type NoticeSend = Arc<dyn Fn(NoticeSendRequest) -> BoxFuture<Result<(), String>> + Send + Sync>;

#[derive(Debug, Clone)]
pub struct NoticeSendRequest {
    pub from: String,
    pub target: String,
    pub device: String,
    pub address: String,
    pub text: String,
    pub idempotency_key: String,
    pub notice: String,
}

/// What the walk needs: the store's ledger and notice marks, this device's id, and the send.
pub struct SubsessionNoticeDeps {
    pub store: Arc<dyn GatewayStoreApi>,
    /// This device's account id, read when a walk starts; `None` when no account device is known here.
    pub this_device: Arc<dyn Fn() -> BoxFuture<Option<String>> + Send + Sync>,
    pub send: NoticeSend,
}

pub fn subsession_notice_text(outside: &OutsideSend) -> String {
    format!(
        "Sub-session notice: thread {} sent delivery {} to {}. It is reported to every session above it; reply only if it needs your action.",
        outside.child, outside.delivery_id, outside.destination
    )
}

/// Takes back `durable_id`'s mark after its send failed, naming both failures when that fails too.
fn taken_back(
    deps: &SubsessionNoticeDeps,
    durable_id: &str,
    notice_id: &str,
    error: String,
) -> String {
    match deps.store.forget_notice_seen(durable_id, notice_id) {
        Ok(()) => error,
        Err(forget) => format!(
            "{error} (the mark of {durable_id} was not taken back: {})",
            forget.message()
        ),
    }
}

/// Sends the notice to every opener above `from` this device holds, and to the first one held elsewhere.
///
/// A local opener is marked before its send: the walk passes the notice on for it, so the opener's own drain
/// (which reads the same mark) and a cycle of openers do not pass it on again; the send failing takes the mark
/// back. A local opener already marked was told before, so the walk goes on above it without a second send. An
/// opener on another device is not marked here: its own device marks it when the notice arrives there, so no
/// mark on this device can stop that device's next hop.
async fn walk(
    deps: &SubsessionNoticeDeps,
    from: &str,
    notice_id: &str,
    text: &str,
) -> Result<(), String> {
    let here = (deps.this_device)().await;
    let mut visited = BTreeSet::from([from.to_owned()]);
    let mut at = from.to_owned();
    loop {
        let opener = deps
            .store
            .thread_opener(&at)
            .map_err(|error| error.message())?;
        let Some(opener) = opener else { return Ok(()) };
        let target = opener.creator_durable_id.clone();
        if !visited.insert(target.clone()) {
            return Ok(());
        }
        // An opener recorded with no device, or with this device's id, is held here.
        let local = match opener.creator_device.as_deref() {
            None => true,
            Some(device) => here.as_deref() == Some(device),
        };
        let device = opener
            .creator_device
            .clone()
            .or_else(|| here.clone())
            .unwrap_or_default();
        let request = NoticeSendRequest {
            from: from.to_owned(),
            target: target.clone(),
            device: device.clone(),
            address: if local {
                target.clone()
            } else {
                format!("{device}/{target}")
            },
            text: text.to_owned(),
            idempotency_key: format!("subsession-notice:{notice_id}"),
            notice: notice_id.to_owned(),
        };
        if !local {
            return (deps.send)(request).await;
        }
        let first = deps
            .store
            .mark_notice_seen(&target, notice_id, deps.store.now())
            .map_err(|error| error.message())?;
        if first && let Err(error) = (deps.send)(request).await {
            return Err(taken_back(deps, &target, notice_id, error));
        }
        at = target;
    }
}

/// Marks `durable_id` as passing the notice on and walks above it; a repeat ends here, and a walk that fails
/// takes the mark back so the next attempt walks again.
async fn pass_on(
    deps: &SubsessionNoticeDeps,
    durable_id: &str,
    notice_id: &str,
    text: &str,
) -> Result<(), String> {
    let first = deps
        .store
        .mark_notice_seen(durable_id, notice_id, deps.store.now())
        .map_err(|error| error.message())?;
    if !first {
        return Ok(());
    }
    match walk(deps, durable_id, notice_id, text).await {
        Ok(()) => Ok(()),
        Err(error) => Err(taken_back(deps, durable_id, notice_id, error)),
    }
}

/// The first hop: `child` made an outside send, and its openers on this device and the first one
/// elsewhere hear of it.
pub async fn originate_subsession_notice(
    deps: &SubsessionNoticeDeps,
    outside: &OutsideSend,
) -> Result<(), String> {
    pass_on(
        deps,
        &outside.child,
        &outside.delivery_id,
        &subsession_notice_text(outside),
    )
    .await
}

/// A notice admitted into `receiver` (senpi `external_message_admitted`), read off the admitted row itself:
/// `notice_id` is its envelope's marker and `body` its text. When `receiver` has not passed this notice on,
/// the same notice goes on up.
pub async fn forward_admitted_notice(
    deps: &SubsessionNoticeDeps,
    receiver: &str,
    notice_id: &str,
    body: &str,
) -> Result<(), String> {
    pass_on(deps, receiver, notice_id, body).await
}

/// `forward_admitted_notice` for a delivery as the model reads it: the notice is the header's `notice=`, the
/// body the JSON line under it.
pub async fn forward_received_notice(
    deps: &SubsessionNoticeDeps,
    receiver: &str,
    text: &str,
) -> Result<(), String> {
    let Some(notice_id) = delivery_notice_of(text) else {
        return Ok(());
    };
    let Some(body) = delivery_body_of(text) else {
        return Ok(());
    };
    forward_admitted_notice(deps, receiver, &notice_id, &body).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::thread::provenance::render_delivery_text;
    use crate::thread::store::{GatewayStoreOptions, create_gateway_store};
    use crate::thread::store_extension_facade::ThreadCreationRecord;
    use crate::thread::types::{
        DeliveryRow, EnvelopeOrigin, GatewayDeliveryMode, Provenance, StoredDeliveryEnvelope,
    };
    use std::sync::Mutex;

    fn device(
        id: &str,
    ) -> (
        SubsessionNoticeDeps,
        tempfile::TempDir,
        Arc<Mutex<Vec<NoticeSendRequest>>>,
    ) {
        device_failing(id, Arc::new(Mutex::new(Vec::new())))
    }

    /// A device whose send refuses every target listed in `failing`.
    fn device_failing(
        id: &str,
        failing: Arc<Mutex<Vec<String>>>,
    ) -> (
        SubsessionNoticeDeps,
        tempfile::TempDir,
        Arc<Mutex<Vec<NoticeSendRequest>>>,
    ) {
        let dir = tempfile::tempdir().expect("tempdir");
        let store = create_gateway_store(GatewayStoreOptions::new(
            dir.path().to_string_lossy().into_owned(),
        ))
        .expect("store");
        let sent: Arc<Mutex<Vec<NoticeSendRequest>>> = Arc::new(Mutex::new(Vec::new()));
        let recorded = sent.clone();
        let here = id.to_owned();
        let deps = SubsessionNoticeDeps {
            store: store.clone(),
            this_device: Arc::new(move || {
                let here = here.clone();
                Box::pin(async move { Some(here) })
            }),
            send: Arc::new(move |notice| {
                let recorded = recorded.clone();
                let refused = failing.lock().expect("failing").contains(&notice.target);
                Box::pin(async move {
                    if refused {
                        return Err(format!("overloaded: {} took nothing", notice.target));
                    }
                    recorded.lock().expect("sent").push(notice);
                    Ok(())
                })
            }),
        };
        (deps, dir, sent)
    }

    fn record(deps: &SubsessionNoticeDeps, creator: &str, created: &str, device: Option<&str>) {
        deps.store
            .record_thread_creation(
                &ThreadCreationRecord {
                    creator_durable_id: creator.into(),
                    created_durable_id: created.into(),
                    creator_device: device.map(str::to_owned),
                    created_device: None,
                },
                deps.store.now(),
            )
            .expect("record");
    }

    fn row(notice: &str, body: &str) -> DeliveryRow {
        DeliveryRow {
            delivery_id: "row-on-b".into(),
            target_durable_id: "lead".into(),
            seq: 1,
            sender: "session:child".into(),
            sender_turn: None,
            envelope: StoredDeliveryEnvelope {
                provenance: Some(Provenance {
                    workspace: "w".into(),
                    project: "p".into(),
                    lane: None,
                    session: None,
                }),
                origin: EnvelopeOrigin::Session {
                    session: "child".into(),
                },
                actor: "child".into(),
                via: vec!["child".into()],
                root_id: "r".into(),
                hop: 1,
                delivery_id: "row-on-b".into(),
                notice: Some(notice.into()),
            },
            body: body.into(),
            bytes: body.len() as i64,
            mode_requested: GatewayDeliveryMode::Auto,
            mode_effective: Some(crate::thread::types::EffectiveLane::FollowUp),
            expected_turn_id: None,
            state: crate::thread::types::DeliveryState::Queued,
            reason: None,
            admitted_by: None,
            claimed_at: None,
            attempt: 0,
            admission_kind: None,
            wait_kind: None,
            turn_epoch: None,
            root_id: "r".into(),
            hop: 1,
            created_at: 1,
            updated_at: 1,
            expires_at: 2,
            ledger_id: None,
            verbatim_text: None,
            verbatim_display_text: None,
            collapse_key: None,
            reserved_turn_epoch: None,
        }
    }

    fn outside_send() -> OutsideSend {
        OutsideSend {
            delivery_id: "dlv-1".into(),
            child: "child".into(),
            destination: "chat:C123".into(),
        }
    }

    #[test]
    fn root_lead_and_child_on_this_device_each_get_one_notice() {
        let (deps, _dir, sent) = device("dev-a");
        record(&deps, "root", "lead", Some("dev-a"));
        record(&deps, "lead", "child", Some("dev-a"));
        futures::executor::block_on(originate_subsession_notice(&deps, &outside_send()))
            .expect("originate");
        let sent = sent.lock().expect("sent");
        let seen: Vec<(&str, &str, &str, &str)> = sent
            .iter()
            .map(|notice| {
                (
                    notice.target.as_str(),
                    notice.device.as_str(),
                    notice.idempotency_key.as_str(),
                    notice.notice.as_str(),
                )
            })
            .collect();
        assert_eq!(
            seen,
            vec![
                ("lead", "dev-a", "subsession-notice:dlv-1", "dlv-1"),
                ("root", "dev-a", "subsession-notice:dlv-1", "dlv-1"),
            ]
        );
        assert_eq!(sent[0].text, sent[1].text);
        for fact in ["child", "chat:C123", "dlv-1"] {
            assert!(sent[0].text.contains(fact), "{}", sent[0].text);
        }
    }

    #[test]
    fn the_walk_stops_at_the_first_opener_on_another_device() {
        let (deps, _dir, sent) = device("dev-a");
        record(&deps, "root", "lead", Some("dev-b"));
        record(&deps, "lead", "child", Some("dev-b"));
        futures::executor::block_on(originate_subsession_notice(&deps, &outside_send()))
            .expect("originate");
        let sent = sent.lock().expect("sent");
        assert_eq!(sent.len(), 1);
        assert_eq!(sent[0].target, "lead");
        assert_eq!(sent[0].device, "dev-b");
        assert_eq!(sent[0].address, "dev-b/lead");
        assert_eq!(sent[0].from, "child");
    }

    #[test]
    fn a_notice_arriving_on_the_openers_device_continues_to_the_root() {
        let (a, _dir_a, a_sent) = device("dev-a");
        record(&a, "lead", "child", Some("dev-b"));
        futures::executor::block_on(originate_subsession_notice(&a, &outside_send()))
            .expect("originate");
        let arriving = a_sent.lock().expect("sent")[0].clone();

        let (b, _dir_b, b_sent) = device("dev-b");
        record(&b, "root", "lead", Some("dev-b"));
        let text = render_delivery_text(&row(&arriving.notice, &arriving.text));
        futures::executor::block_on(forward_received_notice(&b, "lead", &text)).expect("forward");
        let b_sent = b_sent.lock().expect("sent");
        assert_eq!(b_sent.len(), 1);
        assert_eq!(b_sent[0].target, "root");
        assert_eq!(b_sent[0].idempotency_key, "subsession-notice:dlv-1");
        assert_eq!(b_sent[0].notice, "dlv-1");
        assert_eq!(b_sent[0].text, arriving.text);
    }

    #[test]
    fn a_received_notice_is_passed_on_once() {
        let (deps, _dir, sent) = device("dev-a");
        record(&deps, "root", "lead", Some("dev-b"));
        let text = render_delivery_text(&row(
            "dlv-1",
            "Sub-session notice: thread child sent delivery dlv-1 to chat:C123.",
        ));
        futures::executor::block_on(forward_received_notice(&deps, "lead", &text)).expect("first");
        futures::executor::block_on(forward_received_notice(&deps, "lead", &text)).expect("second");
        let targets: Vec<String> = sent
            .lock()
            .expect("sent")
            .iter()
            .map(|notice| notice.target.clone())
            .collect();
        assert_eq!(targets, vec!["root".to_owned()]);
    }

    #[test]
    fn a_cycle_of_openers_ends_with_each_session_told_once() {
        let (deps, _dir, sent) = device("dev-a");
        record(&deps, "b", "a", Some("dev-a"));
        record(&deps, "a", "b", Some("dev-a"));
        record(&deps, "a", "child", Some("dev-a"));
        futures::executor::block_on(originate_subsession_notice(&deps, &outside_send()))
            .expect("originate");
        let targets: Vec<String> = sent
            .lock()
            .expect("sent")
            .iter()
            .map(|notice| notice.target.clone())
            .collect();
        assert_eq!(targets, vec!["a".to_owned(), "b".to_owned()]);
    }

    #[test]
    fn a_failed_send_takes_its_marks_back_so_the_next_notice_reaches_every_opener() {
        let failing = Arc::new(Mutex::new(vec!["root".to_owned()]));
        let (deps, _dir, sent) = device_failing("dev-a", failing.clone());
        record(&deps, "root", "lead", Some("dev-a"));
        record(&deps, "lead", "child", Some("dev-a"));
        let failed =
            futures::executor::block_on(originate_subsession_notice(&deps, &outside_send()))
                .expect_err("root refused");
        assert!(failed.contains("overloaded"), "{failed}");
        assert!(
            deps.store
                .mark_notice_seen("root", "dlv-1", deps.store.now())
                .expect("mark"),
            "the refused opener's mark was taken back"
        );
        deps.store
            .forget_notice_seen("root", "dlv-1")
            .expect("forget");

        failing.lock().expect("failing").clear();
        futures::executor::block_on(originate_subsession_notice(&deps, &outside_send()))
            .expect("retry");
        let targets: Vec<String> = sent
            .lock()
            .expect("sent")
            .iter()
            .map(|notice| notice.target.clone())
            .collect();
        assert_eq!(
            targets,
            vec!["lead".to_owned(), "root".to_owned()],
            "lead was told once, root on the retry"
        );
    }

    #[test]
    fn an_admitted_notice_walks_two_local_hops_and_the_openers_own_admission_adds_none() {
        let (deps, _dir, sent) = device("dev-b");
        record(&deps, "grand", "root", Some("dev-b"));
        record(&deps, "root", "lead", Some("dev-b"));
        futures::executor::block_on(forward_admitted_notice(
            &deps,
            "lead",
            "dlv-1",
            "Sub-session notice: thread child sent delivery dlv-1 to chat:C123.",
        ))
        .expect("lead forwards");
        // root's own drain admits the notice the walk queued for it: root was already passed on.
        futures::executor::block_on(forward_admitted_notice(
            &deps,
            "root",
            "dlv-1",
            "Sub-session notice: thread child sent delivery dlv-1 to chat:C123.",
        ))
        .expect("root admits");
        let seen: Vec<(String, String)> = sent
            .lock()
            .expect("sent")
            .iter()
            .map(|notice| (notice.target.clone(), notice.address.clone()))
            .collect();
        assert_eq!(
            seen,
            vec![
                ("root".to_owned(), "root".to_owned()),
                ("grand".to_owned(), "grand".to_owned()),
            ]
        );
    }

    #[test]
    fn an_ordinary_delivery_and_an_orphan_send_nothing() {
        let (deps, _dir, sent) = device("dev-a");
        let mut ordinary = row("dlv-1", "hi");
        ordinary.envelope.notice = None;
        futures::executor::block_on(forward_received_notice(
            &deps,
            "lead",
            &render_delivery_text(&ordinary),
        ))
        .expect("forward");
        futures::executor::block_on(originate_subsession_notice(
            &deps,
            &OutsideSend {
                delivery_id: "dlv-9".into(),
                child: "orphan".into(),
                destination: "chat:C1".into(),
            },
        ))
        .expect("originate");
        assert!(sent.lock().expect("sent").is_empty());
    }
}
