//! A sub-session notice over the real remote path (#15221 row 25, PR #318 review HIGH 1/HIGH 2): device A's walk
//! reaches an opener on device B through the remote thread port with the notice on its relay frame
//! (`device_service::engine_record`), B's delivery consumer takes the record in (`intake_record` -> store `intake`),
//! B's session drain admits the row, and the admitted row's notice goes on up B's local openers, two hops, with
//! each device's own id read from its remote surface. Only the device service between the two consumers is faked:
//! it turns the engine record a port sends into the record the receiving consumer is handed.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use maho_omo_gateway::thread::adapter::{
    AdmitResult, BoxFuture, DrainWakeEvent, EndpointLiveness, ExternalAdmissionKind,
    GatewayEndpointPort, GatewayEndpointRef, GatewayWakeReply, RuntimePhase, SessionAdmissionGate,
    SessionRuntimePort, WakeReason,
};
use maho_omo_gateway::thread::component::{
    GatewayThreadComponent, GatewayThreadComponentOptions, create_gateway_thread_component,
};
use maho_omo_gateway::thread::consumer::delivery_consumer::{
    ConsumerStart, DeliveryConsumerOptions, create_delivery_consumer,
};
use maho_omo_gateway::thread::consumer::port::{
    DeliveryInboundEvent, DeliveryPendingPair, DeliveryServicePort, DrainedReply, HoldsListener,
    InboundListener, PortClosed, PortRefusal, PortUnsubscribe, WakeSwitchListener,
};
use maho_omo_gateway::thread::control::locate::{LocatedControl, RemoteControlLocator};
use maho_omo_gateway::thread::engine::{GatewayResolution, GatewayTarget};
use maho_omo_gateway::thread::errors::thread_tool_failure;
use maho_omo_gateway::thread::intake_admission::IntakeAdmission;
use maho_omo_gateway::thread::remote::device_service::engine_record;
use maho_omo_gateway::thread::remote::ports::{
    ClientDeviceRow, RemoteClient, RemoteFailure, RemoteLocateOutcome, RemoteSessionRow,
    RemoteSessionsPort, RemoteThreadSurface, ServiceStatus,
};
use maho_omo_gateway::thread::remote::{RemoteAddress, RemoteSendOptions, RemoteThreadPort};
use maho_omo_gateway::thread::store::{
    GatewayStoreOptions, SqliteGatewayStore, create_gateway_store,
};
use maho_omo_gateway::thread::store_api::GatewayStoreApi;
use maho_omo_gateway::thread::store_extension_facade::ThreadCreationRecord;
use maho_omo_gateway::thread::subsession_notice::{OutsideSend, originate_subsession_notice};
use maho_omo_gateway::thread::types::{
    AdmissionLedger, GatewayDeliveryMode, GatewayEndpointKind, Provenance,
};
use serde_json::{Value, json};

use crate::wake_support::write_session_file;

const CHILD: &str = "child";
const LEAD: &str = "lead";
const ROOT: &str = "root";
const GRAND: &str = "grand";
const WAIT: Duration = Duration::from_secs(10);

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn open(dir: &Path) -> Arc<SqliteGatewayStore> {
    create_gateway_store(GatewayStoreOptions::new(dir.to_string_lossy().into_owned()))
        .expect("store")
}

fn record(store: &dyn GatewayStoreApi, creator: &str, created: &str, device: &str) {
    store
        .record_thread_creation(
            &ThreadCreationRecord {
                creator_durable_id: creator.into(),
                created_durable_id: created.into(),
                creator_device: Some(device.into()),
                created_device: None,
            },
            store.now(),
        )
        .expect("record");
}

/// The account surface of one device: only its own id matters here.
struct Account {
    here: String,
}

impl RemoteClient for Account {
    fn devices_list(&self) -> BoxFuture<Result<Vec<ClientDeviceRow>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn service_status(&self) -> BoxFuture<Result<ServiceStatus, RemoteFailure>> {
        Box::pin(async {
            Ok(ServiceStatus {
                state: "connected".to_owned(),
                device_id: None,
            })
        })
    }
}

impl RemoteSessionsPort for Account {
    fn this_device(&self) -> BoxFuture<Option<String>> {
        let here = self.here.clone();
        Box::pin(async move { Some(here) })
    }

    fn sessions(
        &self,
        _device: Option<String>,
    ) -> BoxFuture<Result<Vec<RemoteSessionRow>, String>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn locate(&self, _device: String, _engine_id: String) -> BoxFuture<RemoteLocateOutcome> {
        Box::pin(async {
            RemoteLocateOutcome::Refused {
                reason: "unknown_session".to_owned(),
            }
        })
    }
}

struct Locator {
    surface: Arc<RemoteThreadSurface>,
}

impl Locator {
    fn of(here: &str) -> Arc<dyn RemoteControlLocator> {
        let account = Arc::new(Account {
            here: here.to_owned(),
        });
        Arc::new(Self {
            surface: Arc::new(RemoteThreadSurface::new(account.clone(), account, None)),
        })
    }
}

impl RemoteControlLocator for Locator {
    fn locate(
        &self,
        _address: String,
        _all_scope: bool,
        _caller_id: String,
    ) -> BoxFuture<Option<LocatedControl>> {
        Box::pin(async { None })
    }

    fn remote_surface(&self) -> Option<&RemoteThreadSurface> {
        Some(&self.surface)
    }

    fn remote_surface_arc(&self) -> Option<Arc<RemoteThreadSurface>> {
        Some(self.surface.clone())
    }
}

/// Device B's delivery service as its consumer sees it: the consumer's inbound listener, and every answer.
#[derive(Default)]
struct ServicePort {
    inbound: Mutex<Option<InboundListener>>,
    answers: Mutex<Vec<Value>>,
}

impl DeliveryServicePort for ServicePort {
    fn serve(&self, _agent_dir: &str, _version: i64) -> Result<Value, PortRefusal> {
        Ok(json!({}))
    }

    fn answer(
        &self,
        _sender_device: &str,
        _command_id: &str,
        reply: &Value,
    ) -> Result<(), PortRefusal> {
        lock(&self.answers).push(reply.clone());
        Ok(())
    }

    fn held(&self, _ask_id: &str, _holds: bool) -> Result<(), PortRefusal> {
        Ok(())
    }

    fn peer_admitted(&self, device: &str) -> Result<bool, PortRefusal> {
        Ok(device == "dev-a")
    }

    fn pending(&self, _pairs: &[DeliveryPendingPair]) -> Result<(), PortRefusal> {
        Ok(())
    }

    fn drained(&self, _pair: &DeliveryPendingPair) -> Result<DrainedReply, PortRefusal> {
        Ok(DrainedReply::Released)
    }

    fn on_inbound(&self, listener: InboundListener) -> PortUnsubscribe {
        *lock(&self.inbound) = Some(listener);
        Box::new(|| {})
    }

    fn on_holds(&self, _listener: HoldsListener) -> PortUnsubscribe {
        Box::new(|| {})
    }

    fn on_wake(&self, _listener: WakeSwitchListener) -> PortUnsubscribe {
        Box::new(|| {})
    }

    fn on_closed(&self, _callback: PortClosed) {}

    fn close(&self) {}
}

/// Device A's remote thread port: the frame it builds is the device service's own (`engine_record`), and the device
/// service between A and B hands it to B's consumer as the record its relay leg writes.
struct RelayPort {
    service: Arc<ServicePort>,
    frames: Mutex<Vec<(RemoteAddress, Value)>>,
}

impl RemoteThreadPort for RelayPort {
    fn send(
        &self,
        address: RemoteAddress,
        message: String,
        mode: Option<GatewayDeliveryMode>,
    ) -> BoxFuture<Value> {
        self.send_with_options(
            address,
            message,
            RemoteSendOptions {
                mode,
                ..RemoteSendOptions::default()
            },
        )
    }

    fn send_with_options(
        &self,
        address: RemoteAddress,
        message: String,
        options: RemoteSendOptions,
    ) -> BoxFuture<Value> {
        assert_eq!(options.mode, Some(GatewayDeliveryMode::FollowUp));
        let frame = engine_record("follow_up", &message, None, options.notice.as_deref());
        lock(&self.frames).push((address.clone(), frame.clone()));
        let _ = notice; // a frame keyed per hop is told apart by its own receipt; the notice rides the envelope
        let mut handed = json!({
            "deliveryId": "relay-1",
            "text": frame["message"],
            "displayText": frame["message"],
            "sender": { "kind": "agent", "sessionId": CHILD },
            "deliverAs": "followUp",
            "chainCount": 1,
        });
        if let Some(notice) = frame.get("notice") {
            handed["notice"] = notice.clone();
        }
        let listener = lock(&self.service.inbound)
            .clone()
            .expect("B's consumer serves");
        listener(&DeliveryInboundEvent {
            command_id: "cmd-1".to_owned(),
            sender_device: "dev-a".to_owned(),
            durable_id: address.session,
            record: handed,
        });
        Box::pin(async { json!({ "kind": "ok" }) })
    }
}

fn runtime_port(admitted: Arc<Mutex<Vec<String>>>) -> SessionRuntimePort {
    SessionRuntimePort {
        phase: Arc::new(|| RuntimePhase::Idle),
        admission_gate: Arc::new(|| SessionAdmissionGate {
            can_admit: true,
            hold_reason: None,
            editor_revision: 1,
            turn_epoch: 1,
        }),
        admit_external_message: Arc::new(move |input| {
            lock(&admitted).push(input.text.clone());
            Ok(AdmitResult {
                kind: ExternalAdmissionKind::Started,
                turn_epoch: 1,
            })
        }),
        reserve_turns_through: None,
        list_admitted_deliveries: Arc::new(AdmissionLedger::default),
    }
}

fn provenance() -> Provenance {
    Provenance {
        workspace: "unclassified".into(),
        project: "test".into(),
        lane: None,
        session: None,
    }
}

struct Device {
    durable_id: &'static str,
    store: Arc<dyn GatewayStoreApi>,
    locator: Arc<dyn RemoteControlLocator>,
    resolve_local: Vec<&'static str>,
    endpoints: GatewayEndpointPort,
    remote_thread_port: Option<Arc<dyn RemoteThreadPort>>,
    admitted: Arc<Mutex<Vec<String>>>,
    /// Every line the session's gateway logs (a notice that was not passed on is logged, never returned).
    logs: Arc<Mutex<Vec<String>>>,
}

fn component(device: Device) -> GatewayThreadComponent {
    let local = device.resolve_local.clone();
    let durable_id = device.durable_id;
    let logs = device.logs.clone();
    create_gateway_thread_component(Arc::new(GatewayThreadComponentOptions {
        store: device.store,
        runtime: runtime_port(device.admitted),
        durable_id: durable_id.into(),
        session_path: Arc::new(|| None),
        caller_session_id: Arc::new(move || durable_id.to_owned()),
        caller_name: None,
        caller_provenance: Arc::new(provenance),
        resolve: Arc::new(move |address: &str, _| {
            let found = local.contains(&address).then(|| address.to_owned());
            Box::pin(async move {
                match found {
                    Some(id) => GatewayResolution::Ok(GatewayTarget {
                        endpoint: Some(GatewayEndpointRef {
                            kind: GatewayEndpointKind::RpcHost,
                            socket: "/run/maho-test/rpc.sock".into(),
                            routing_id: None,
                            durable_session_id: id.clone(),
                        }),
                        durable_id: id,
                        liveness: EndpointLiveness::Routable,
                    }),
                    None => GatewayResolution::Error(thread_tool_failure(
                        "not_found",
                        "no such thread here",
                        "none",
                        None,
                    )),
                }
            })
        }),
        endpoints: device.endpoints,
        notify: None,
        log: Some(Arc::new(move |line: &str| {
            lock(&logs).push(line.to_owned())
        })),
        host: None,
        caller_workspace_root: Arc::new(String::new),
        sessions_directory: None,
        remote: Some(device.locator),
        caller_reply_targets: Arc::new(Vec::new),
        caller_reply_senders: Arc::new(Vec::new),
        installed_engine_version: None,
        remote_thread_port: device.remote_thread_port,
        admit_intake: Some(Arc::new(|device: &str| {
            if device == "dev-a" {
                IntakeAdmission::Admitted
            } else {
                IntakeAdmission::Refused
            }
        })),
    }))
}

#[tokio::test]
async fn a_notice_relayed_to_another_device_is_kept_on_intake_and_walks_two_local_hops_there() {
    let dir_a = tempfile::tempdir().expect("device A");
    let dir_b = tempfile::tempdir().expect("device B");
    let store_a = open(dir_a.path());
    let store_b = open(dir_b.path());
    // A knows the child was opened by lead on B; B knows lead -> root -> grand, all held on B.
    record(store_a.as_ref(), LEAD, CHILD, "dev-b");
    record(store_b.as_ref(), ROOT, LEAD, "dev-b");
    record(store_b.as_ref(), GRAND, ROOT, "dev-b");

    // Subscribed before anything is sent: every wake B's engine sends to a session it queued a notice for.
    let (woken_tx, mut woken) = tokio::sync::mpsc::unbounded_channel::<String>();
    let endpoints_b = GatewayEndpointPort {
        wake: Arc::new(move |endpoint: GatewayEndpointRef, _ids| {
            let _ = woken_tx.send(endpoint.durable_session_id.clone());
            Box::pin(async {
                GatewayWakeReply {
                    admitted: Vec::new(),
                    unroutable: None,
                }
            })
        }),
        ..GatewayEndpointPort::inert()
    };
    let lead_admitted = Arc::new(Mutex::new(Vec::new()));
    let lead_logs = Arc::new(Mutex::new(Vec::<String>::new()));
    let lead = Arc::new(component(Device {
        durable_id: LEAD,
        store: store_b.clone(),
        locator: Locator::of("dev-b"),
        resolve_local: vec![ROOT, GRAND],
        endpoints: endpoints_b,
        remote_thread_port: None,
        admitted: lead_admitted.clone(),
        logs: lead_logs.clone(),
    }));

    let sessions_b = dir_b.path().join("sessions");
    write_session_file(&sessions_b, LEAD, &json!({}), "--tmp-project--");
    let service = Arc::new(ServicePort::default());
    let errors = Arc::new(Mutex::new(Vec::<String>::new()));
    let consumer = create_delivery_consumer(DeliveryConsumerOptions {
        store: store_b.clone(),
        port: service.clone(),
        agent_dir: dir_b.path().to_string_lossy().into_owned(),
        sessions_directory: sessions_b,
        chain_count_limit: Arc::new(|_| None),
        wake: {
            let lead = lead.clone();
            Arc::new(move |durable_id: &str| {
                assert_eq!(durable_id, LEAD);
                lead.drain
                    .drain(&DrainWakeEvent {
                        reason: WakeReason::Start,
                        delivery_ids: None,
                    })
                    .map(|_| ())
                    .map_err(|error| error.to_string())
            })
        },
        on_error: Some({
            let errors = errors.clone();
            Arc::new(move |error| lock(&errors).push(error))
        }),
    });
    assert_eq!(consumer.start(), Ok(ConsumerStart::Serving));

    let relay = Arc::new(RelayPort {
        service: service.clone(),
        frames: Mutex::new(Vec::new()),
    });
    let child = component(Device {
        durable_id: CHILD,
        store: store_a.clone(),
        locator: Locator::of("dev-a"),
        resolve_local: Vec::new(),
        endpoints: GatewayEndpointPort::inert(),
        remote_thread_port: Some(relay.clone() as Arc<dyn RemoteThreadPort>),
        admitted: Arc::new(Mutex::new(Vec::new())),
        logs: Arc::new(Mutex::new(Vec::new())),
    });

    originate_subsession_notice(
        &child.notices,
        &OutsideSend {
            delivery_id: "dlv-1".into(),
            child: CHILD.into(),
            destination: "chat:C123".into(),
        },
    )
    .await
    .expect("the notice leaves device A");

    let mut reached = Vec::new();
    for _ in 0..2 {
        let Ok(target) = tokio::time::timeout(WAIT, woken.recv()).await else {
            // What B did with the relayed record, so a stalled hop names where it stopped.
            let rows = |target: &str| -> Vec<String> {
                store_b
                    .list(Some(target), None)
                    .unwrap_or_default()
                    .iter()
                    .map(|row| format!("{:?} notice={:?}", row.state, row.envelope.notice))
                    .collect()
            };
            panic!(
                "B's walk did not queue the next notice in time (reached {reached:?}); consumer errors {:?}; \
                 service answers {:?}; lead admitted {}; lead's gateway log {:?}; rows lead {:?} root {:?} grand {:?}",
                lock(&errors),
                lock(&service.answers),
                lock(&lead_admitted).len(),
                lock(&lead_logs),
                rows(LEAD),
                rows(ROOT),
                rows(GRAND),
            );
        };
        reached.push(target.expect("B's engine is alive"));
    }
    consumer.idle();
    assert_eq!(reached, vec![ROOT.to_owned(), GRAND.to_owned()]);
    assert!(lock(&errors).is_empty(), "{:?}", lock(&errors));
    assert!(lock(&lead_logs).is_empty(), "{:?}", lock(&lead_logs));

    // The frame device A sent: B's lead by its device address, with the notice on it.
    let frames = lock(&relay.frames).clone();
    assert_eq!(frames.len(), 1);
    assert_eq!(frames[0].0.device, "dev-b");
    assert_eq!(frames[0].0.session, LEAD);
    assert_eq!(frames[0].1["type"], "follow_up");
    assert_eq!(frames[0].1["notice"], "dlv-1");
    assert_eq!(lock(&service.answers)[0]["kind"], "queued");

    // B kept the notice on the intake row, admitted it into lead, and queued it for root and grand.
    let intake = store_b
        .list(Some(LEAD), None)
        .expect("lead's rows")
        .into_iter()
        .find(|row| row.ledger_id.is_some())
        .expect("the intake row");
    assert_eq!(intake.envelope.notice.as_deref(), Some("dlv-1"));
    assert_eq!(lock(&lead_admitted).len(), 1);
    for target in [ROOT, GRAND] {
        let rows = store_b.list(Some(target), None).expect("rows");
        assert_eq!(rows.len(), 1, "{target} is told once");
        assert_eq!(rows[0].envelope.notice.as_deref(), Some("dlv-1"));
        assert_eq!(
            rows[0].body, intake.body,
            "{target} reads the text lead was sent"
        );
        for fact in [CHILD, "dlv-1", "chat:C123"] {
            assert!(rows[0].body.contains(fact), "{}", rows[0].body);
        }
    }

    // Device A never marked lead: B's own mark is what stops a repeat there.
    assert!(
        store_a
            .mark_notice_seen(LEAD, "dlv-1", store_a.now())
            .expect("mark")
    );
    assert!(
        !store_b
            .mark_notice_seen(LEAD, "dlv-1", store_b.now())
            .expect("mark")
    );
}

#[tokio::test]
async fn a_notice_relayed_without_a_device_service_is_refused_and_takes_its_mark_back() {
    let dir = tempfile::tempdir().expect("device A");
    let store = open(dir.path());
    record(store.as_ref(), LEAD, CHILD, "dev-b");
    let child = component(Device {
        durable_id: CHILD,
        store: store.clone(),
        locator: Locator::of("dev-a"),
        resolve_local: Vec::new(),
        endpoints: GatewayEndpointPort::inert(),
        remote_thread_port: None,
        admitted: Arc::new(Mutex::new(Vec::new())),
        logs: Arc::new(Mutex::new(Vec::new())),
    });
    let outside = OutsideSend {
        delivery_id: "dlv-2".into(),
        child: CHILD.into(),
        destination: "chat:C123".into(),
    };
    let refused = originate_subsession_notice(&child.notices, &outside)
        .await
        .expect_err("no port reaches dev-b");
    assert!(refused.starts_with("host_unavailable"), "{refused}");
    assert!(
        store
            .mark_notice_seen(CHILD, "dlv-2", store.now())
            .expect("mark"),
        "the child's mark was taken back, so a later attempt walks again"
    );
}
