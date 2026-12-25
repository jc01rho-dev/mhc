//! End-to-end landing-wait checks driven by real macOS and X11 window listings.
//!
//! The fake scenario's own windows mark `placement: "unknown"`, so a background click only waits
//! for cursor landing when the real platform enumerator reports `Placement::Current`.

use std::collections::BTreeSet;
use std::sync::{Arc, Mutex};

use omo_computer_backend_fake::{
    FakeBackend, FakeClock, FakeScenario, Persona, RecordingSink, StopPathScript,
};
use omo_computer_backend_macos::capture::enumerate as macos_enumerate;
use omo_computer_backend_macos::capture::placement::{ManagedDisplay, SpaceFault, SpaceReader};
use omo_computer_backend_macos::capture::seam::{CaptureHelper, CaptureOs, SkylightCapture};
use omo_computer_backend_macos::capture::types::{
    AxWindowFacts, CaptureFault, CgWindow, DisplayRecord,
};
use omo_computer_core::backend::{
    Backend, BackendClock, BackendResult, CaptureOptions, Delivered, EpochSource, FrameBytes,
    PermissionProbe, Presence, Refusal, Route, SettleSource, StopListener, TaggedInput, Target,
    WindowFilter, WindowList,
};
use omo_computer_core::capabilities::Capabilities;
use omo_computer_core::intervention::InterventionSource;
use omo_computer_core::listing::{CodeIdentity, Placement, Rect};
use omo_computer_core::params::{ClickParams, Point};
use omo_computer_core::paths::Roots;
use omo_computer_core::report::Platform;
use omo_computer_core::results::DisplayInfo;
use omo_computer_session::presence::reports::CursorPlacement;
use omo_computer_session::Session;
use serde_json::{json, Value};

const SCENARIO: &str = r#"{
  "displays": [
    {"id":"1","name":"Display","x":0,"y":0,"width":800,"height":600,"scale":1,"pixelX":0,"pixelY":0,"pixelWidth":800,"pixelHeight":600,"isPrimary":true}
  ],
  "windows": [
    {"id":"101","title":"Note","app":"Notes","pid":4242,"x":100,"y":120,"width":200,"height":100,"focused":true,"placement":"unknown"},
    {"id":"102","title":"Away","app":"Notes","pid":4242,"x":300,"y":120,"width":200,"height":100,"focused":false,"placement":"unknown"}
  ]
}"#;

fn params<T: serde::de::DeserializeOwned>(value: Value) -> T {
    serde_json::from_value(value).expect("params parse")
}

fn click(target: &str, x: u32, call_id: &str) -> ClickParams {
    params(json!({ "target": target, "x": x, "y": 10, "callId": call_id }))
}

type WindowListFn = Box<dyn FnMut(&WindowFilter) -> BackendResult<WindowList> + Send>;

struct ListedBackend {
    fake: FakeBackend,
    list: WindowListFn,
    sent_at: Arc<Mutex<Vec<u64>>>,
}

impl Backend for ListedBackend {
    fn capabilities(&self) -> Capabilities {
        self.fake.capabilities()
    }

    fn windows(&mut self, filter: &WindowFilter) -> BackendResult<WindowList> {
        (self.list)(filter)
    }

    fn displays(&mut self) -> BackendResult<Vec<DisplayInfo>> {
        self.fake.displays()
    }

    fn capture(&mut self, target: &Target, options: &CaptureOptions) -> BackendResult<FrameBytes> {
        self.fake.capture(target, options)
    }

    fn post_input(&mut self, input: &TaggedInput, route: Route) -> BackendResult<Delivered> {
        self.sent_at
            .lock()
            .expect("sent_at lock")
            .push(self.fake.clock().now_ms());
        self.fake.post_input(input, route)
    }

    fn stop_listener(&mut self) -> BackendResult<Box<dyn StopListener>> {
        self.fake.stop_listener()
    }

    fn probe_permissions(&self) -> PermissionProbe {
        self.fake.probe_permissions()
    }

    fn epoch_source(&mut self) -> Box<dyn EpochSource> {
        self.fake.epoch_source()
    }

    fn presence(&mut self) -> Option<Box<dyn Presence>> {
        self.fake.presence()
    }

    fn intervention(&self) -> Option<&dyn InterventionSource> {
        self.fake.intervention()
    }

    fn code_identity(&self, pid: u32) -> Option<CodeIdentity> {
        self.fake.code_identity(pid)
    }

    fn executable_path(&self, pid: u32) -> Option<String> {
        self.fake.executable_path(pid)
    }

    fn platform(&self) -> Option<Platform> {
        self.fake.platform()
    }

    fn self_chain(&self) -> Option<Vec<u32>> {
        self.fake.self_chain()
    }

    fn host_consent(&self) -> Option<Value> {
        self.fake.host_consent()
    }

    fn set_stop_chord(&mut self, chord: Option<&str>) -> BackendResult<()> {
        self.fake.set_stop_chord(chord)
    }

    fn clock(&self) -> Option<&dyn BackendClock> {
        Backend::clock(&self.fake)
    }

    fn reduced_motion(&self) -> bool {
        self.fake.reduced_motion()
    }

    fn settle_source(&mut self) -> Option<Box<dyn SettleSource>> {
        self.fake.settle_source()
    }
}

struct SessionHarness {
    _dir: tempfile::TempDir,
    clock: FakeClock,
    sent_at: Arc<Mutex<Vec<u64>>>,
    session: Session,
}

fn open_session(
    persona: Persona,
    list: impl FnMut(&WindowFilter) -> BackendResult<WindowList> + Send + 'static,
) -> SessionHarness {
    let dir = tempfile::tempdir().expect("tempdir");
    let roots = Roots {
        state: dir.path().to_owned(),
        runtime: dir.path().to_owned(),
    };
    let fake = FakeBackend::with_parts(
        FakeScenario::from_json(SCENARIO).expect("scenario"),
        FakeClock::from_seam(Some("17")).expect("clock"),
        RecordingSink::default(),
    )
    .with_persona(persona)
    .with_stop_path(StopPathScript::Live);
    let clock = fake.clock();
    let sent_at = Arc::new(Mutex::new(Vec::new()));
    let backend = ListedBackend {
        fake,
        list: Box::new(list),
        sent_at: Arc::clone(&sent_at),
    };
    let mut session = Session::for_roots(Box::new(backend), &roots);
    session
        .open(params(json!({ "reportMode": "object" })))
        .expect("open");
    session.stop_path_start(params(json!({})));
    SessionHarness {
        _dir: dir,
        clock,
        sent_at,
        session,
    }
}

struct StubMacOs {
    windows: Vec<CgWindow>,
}

impl SpaceReader for StubMacOs {
    fn window_spaces(&mut self, number: u32) -> Result<Vec<u64>, SpaceFault> {
        match number {
            101 => Ok(vec![1]),
            102 => Ok(vec![2]),
            _ => Err(SpaceFault::SymbolMissing),
        }
    }

    fn managed_displays(&mut self) -> Result<Vec<ManagedDisplay>, SpaceFault> {
        Ok(vec![ManagedDisplay {
            current: Some(1),
            spaces: vec![1, 2],
        }])
    }
}

impl CaptureOs for StubMacOs {
    fn window_list(&mut self) -> Result<Vec<CgWindow>, Refusal> {
        Ok(self.windows.clone())
    }

    fn process_start(&mut self, _pid: u32) -> Option<u64> {
        Some(1_000)
    }

    fn bundle_id(&mut self, _pid: u32) -> Option<String> {
        Some("com.example.notes".to_owned())
    }

    fn frontmost_pid(&mut self) -> Option<u32> {
        Some(4242)
    }

    fn ax_window(&mut self, _window: &CgWindow) -> Option<AxWindowFacts> {
        Some(AxWindowFacts::default())
    }

    fn displays(&mut self) -> Result<Vec<DisplayRecord>, Refusal> {
        Ok(vec![DisplayRecord {
            id: 1,
            bounds: Rect {
                x: 0.0,
                y: 0.0,
                width: 800.0,
                height: 600.0,
            },
            pixel_width: 800,
            pixel_height: 600,
            main: true,
        }])
    }

    fn skylight(&mut self) -> Option<&mut dyn SkylightCapture> {
        None
    }

    fn helper(&mut self) -> Result<&mut dyn CaptureHelper, CaptureFault> {
        Err(CaptureFault::HelperGone)
    }

    fn helper_pids(&mut self) -> Result<BTreeSet<u32>, Refusal> {
        Ok(BTreeSet::new())
    }
}

#[test]
fn macos_window_listing_drives_landing_wait_for_visible_and_skips_off_screen() {
    let make_os = || StubMacOs {
        windows: vec![
            CgWindow {
                number: 101,
                pid: 4242,
                owner: "Notes".to_owned(),
                title: "Note".to_owned(),
                bounds: Rect {
                    x: 100.0,
                    y: 120.0,
                    width: 200.0,
                    height: 100.0,
                },
                layer: 0,
                on_screen: true,
            },
            CgWindow {
                number: 102,
                pid: 4242,
                owner: "Notes".to_owned(),
                title: "Away".to_owned(),
                bounds: Rect {
                    x: 300.0,
                    y: 120.0,
                    width: 200.0,
                    height: 100.0,
                },
                layer: 0,
                on_screen: false,
            },
        ],
    };

    let mut check_os = make_os();
    let listed = macos_enumerate::list(
        &mut check_os,
        &BTreeSet::from([9999]),
        &WindowFilter::default(),
    )
    .expect("macOS listing");
    assert_eq!(listed.windows[0].placement, Placement::Current);
    assert_eq!(listed.windows[1].placement, Placement::Other);

    let mut visible = open_session(Persona::Macos, move |filter| {
        let mut os = make_os();
        macos_enumerate::list(&mut os, &BTreeSet::from([9999]), filter)
    });
    visible
        .session
        .capture_frame("101", true, None)
        .expect("frame 101");
    let before_first = visible.clock.now_ms();
    visible
        .session
        .click(click("101", 10, "first"))
        .expect("first click");
    let first_sent = visible.sent_at.lock().expect("sent_at")[0];
    assert_eq!(first_sent, before_first + 150);
    assert_eq!(
        visible
            .session
            .cursor_reports()
            .expect("feed")
            .latest()
            .expect("report")
            .placement,
        CursorPlacement::Aim(Point { x: 110.0, y: 130.0 })
    );
    let before_second = visible.clock.now_ms();
    let prev_events = visible.sent_at.lock().expect("sent_at").len();
    visible
        .session
        .click(click("101", 58, "glide"))
        .expect("second click");
    let second_sent = visible.sent_at.lock().expect("sent_at")[prev_events];
    assert_eq!(second_sent, before_second + 300);
    assert_eq!(
        visible
            .session
            .cursor_reports()
            .expect("feed")
            .latest()
            .expect("report")
            .placement,
        CursorPlacement::Aim(Point { x: 158.0, y: 130.0 })
    );

    let mut hidden = open_session(Persona::Macos, move |filter| {
        let mut os = make_os();
        macos_enumerate::list(&mut os, &BTreeSet::from([9999]), filter)
    });
    hidden
        .session
        .capture_frame("102", true, None)
        .expect("frame 102");
    let before_hidden = hidden.clock.now_ms();
    hidden
        .session
        .click(click("102", 58, "offscreen"))
        .expect("off-screen click");
    let hidden_sent = hidden.sent_at.lock().expect("sent_at")[0];
    assert_eq!(hidden_sent, before_hidden);
    assert_eq!(
        hidden
            .session
            .cursor_reports()
            .expect("feed")
            .latest()
            .expect("report")
            .placement,
        CursorPlacement::BadgeOnly(None)
    );
}

#[cfg(target_os = "linux")]
#[test]
fn x11_window_listing_drives_landing_wait_for_current_desktop_and_skips_other_desktop() {
    use omo_computer_backend_x11::capture::server::{
        ClientWindow, Monitor, PixelRect, WindowPlacement,
    };
    use omo_computer_backend_x11::{list_windows, MonitorReading, ProcessFacts, ScaleSource};

    let readings = vec![MonitorReading {
        monitor: Monitor {
            atom: 1,
            name: "DP-1".to_owned(),
            primary: true,
            rect: PixelRect {
                x: 0,
                y: 0,
                width: 800,
                height: 600,
            },
            width_mm: 212,
            height_mm: 159,
        },
        scale: 1.0,
        source: ScaleSource::Assumed,
    }];
    let clients = vec![
        ClientWindow {
            xid: 101,
            title: "Note".to_owned(),
            class: "Notes".to_owned(),
            pid: Some(4242),
            focused: true,
            desktop: Some(0),
            current_desktop: Some(0),
            placement: WindowPlacement {
                rect: PixelRect {
                    x: 100,
                    y: 120,
                    width: 200,
                    height: 100,
                },
                border: 0,
                viewable: true,
                minimized: false,
                visual: 33,
            },
        },
        ClientWindow {
            xid: 102,
            title: "Away".to_owned(),
            class: "Notes".to_owned(),
            pid: Some(4242),
            focused: false,
            desktop: Some(1),
            current_desktop: Some(0),
            placement: WindowPlacement {
                rect: PixelRect {
                    x: 300,
                    y: 120,
                    width: 200,
                    height: 100,
                },
                border: 0,
                viewable: true,
                minimized: false,
                visual: 33,
            },
        },
    ];
    let facts = |_| ProcessFacts {
        start: 1_000,
        elevated: false,
    };

    let listed = list_windows(&clients, &readings, &WindowFilter::default(), &facts);
    assert_eq!(listed.windows[0].placement, Placement::Current);
    assert_eq!(listed.windows[1].placement, Placement::Other);

    let clients_cur = clients.clone();
    let readings_cur = readings.clone();
    let mut visible = open_session(Persona::X11, move |filter| {
        Ok(list_windows(&clients_cur, &readings_cur, filter, &facts))
    });
    visible
        .session
        .capture_frame("101", true, None)
        .expect("frame 101");
    let before_first = visible.clock.now_ms();
    visible
        .session
        .click(click("101", 10, "first"))
        .expect("first click");
    let first_sent = visible.sent_at.lock().expect("sent_at")[0];
    assert_eq!(first_sent, before_first + 150);
    assert_eq!(
        visible
            .session
            .cursor_reports()
            .expect("feed")
            .latest()
            .expect("report")
            .placement,
        CursorPlacement::Aim(Point { x: 110.0, y: 130.0 })
    );
    let before_second = visible.clock.now_ms();
    let prev_events = visible.sent_at.lock().expect("sent_at").len();
    visible
        .session
        .click(click("101", 58, "glide"))
        .expect("second click");
    let second_sent = visible.sent_at.lock().expect("sent_at")[prev_events];
    assert_eq!(second_sent, before_second + 300);
    assert_eq!(
        visible
            .session
            .cursor_reports()
            .expect("feed")
            .latest()
            .expect("report")
            .placement,
        CursorPlacement::Aim(Point { x: 158.0, y: 130.0 })
    );

    let mut hidden = open_session(Persona::X11, move |filter| {
        Ok(list_windows(&clients, &readings, filter, &facts))
    });
    hidden
        .session
        .capture_frame("102", true, None)
        .expect("frame 102");
    let before_hidden = hidden.clock.now_ms();
    hidden
        .session
        .click(click("102", 58, "other-desktop"))
        .expect("other-desktop click");
    let hidden_sent = hidden.sent_at.lock().expect("sent_at")[0];
    assert_eq!(hidden_sent, before_hidden);
    assert_eq!(
        hidden
            .session
            .cursor_reports()
            .expect("feed")
            .latest()
            .expect("report")
            .placement,
        CursorPlacement::BadgeOnly(None)
    );
}
