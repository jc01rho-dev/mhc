//! The guard over the fake backend: a deaf listener refuses before any OS call, and a window
//! owned by the self set is `SelfTarget` on every persona with the sink empty.

use omo_computer_core::error::Reason;
use std::cell::Cell;

use omo_computer_backend_fake::{FakeBackend, FakeMethod, FakeScenario, Persona, StopPathScript};
use omo_computer_core::backend::Backend;
use omo_computer_core::backend::WindowFilter;
use omo_computer_core::listing::WindowInfo;
use omo_computer_core::params::Point;

use super::{Call, Guard, MonotonicClock, Observed, OwnProcess, ProcessSource, ScriptedChain};
use crate::gate::{Gate, VerbKind};
use crate::marker::MemoryMarker;
use crate::resolve::TargetRef;
use crate::self_set::{BrainLock, HostAdditions, ProcessInfo, ProcessSnapshot};
use crate::stop_path::{StopPolicy, Transport};
use crate::supervisor::{NoHolds, Supervisor};

const SCENARIO: &str = r#"{"windows":[{"id":"101","title":"t","app":"Notes","pid":4242,"x":0,"y":0,"width":800,"height":600,"focused":true,"elevated":null}]}"#;

fn fake(script: StopPathScript, persona: Persona) -> FakeBackend {
    FakeBackend::new(FakeScenario::from_json(SCENARIO).expect("scenario"))
        .with_persona(persona)
        .with_stop_path(script)
}

fn guard(source: Box<dyn ProcessSource>) -> Guard {
    let supervisor = Supervisor::new(
        Box::new(MemoryMarker::default()),
        StopPolicy::default_for(Transport::Local),
    );
    Guard::new(supervisor, source, Box::new(MonotonicClock::new()))
}

fn click() -> Call<'static> {
    Call {
        verb: VerbKind::Pointer,
        target: TargetRef::Window("101"),
        points: vec![Point { x: 5.0, y: 5.0 }],
        chord: None,
        force: true,
    }
}

fn admit(
    guard: &mut Guard,
    backend: &mut FakeBackend,
    reads: &Cell<u32>,
) -> Result<(), crate::gate::GateRefusal> {
    guard.observe(&mut || backend.stop_listener(), &mut NoHolds);
    let caps = backend.capabilities();
    let permission = backend.probe_permissions().input;
    let windows = || -> Option<Vec<WindowInfo>> {
        reads.set(reads.get() + 1);
        backend
            .windows(&WindowFilter::default())
            .ok()
            .map(|list| list.windows)
    };
    guard
        .admit(
            &click(),
            Observed {
                screen_locked: caps.session.screen_locked,
                permission,
                windows,
            },
        )
        .map(drop)
}

#[test]
fn deaf_listener_refuses_exec_before_any_os_call() {
    for allow in [false, true] {
        let mut backend = fake(StopPathScript::Deaf, Persona::host());
        let mut guard = guard(Box::new(OwnProcess::default()));
        guard
            .open(
                StopPolicy {
                    allow_host_relay_only: allow,
                },
                HostAdditions::default(),
            )
            .expect("open");
        let deaf_reason = backend.capabilities().stop_path.deaf_reason;
        guard.start(backend.stop_listener(), deaf_reason);
        guard.heartbeat();
        let reads = Cell::new(0);
        let refused = admit(&mut guard, &mut backend, &reads).expect_err("deaf");
        assert_eq!(
            (
                refused.gate,
                refused.refusal.code.wire(),
                refused.refusal.reason
            ),
            (Gate::StopPath, "StopPathUnavailable", Some(Reason::Deaf))
        );
        assert_eq!(reads.get(), 0, "nothing was read for the refused call");
        assert_eq!(backend.calls(FakeMethod::Windows), 0);
        assert!(backend.sink().is_empty(), "{:?}", backend.sink().lines());
        assert_eq!(guard.status().reason.as_deref(), Some("deaf"));
    }
}

/// A process table where pid 4242 is a sibling `omo-computer-*` helper.
struct WithHelper;

impl ProcessSource for WithHelper {
    fn own_pid(&self) -> Option<u32> {
        Some(std::process::id())
    }

    fn snapshot(&self) -> ProcessSnapshot {
        let helper = ProcessInfo {
            pid: 4242,
            ppid: 1,
            start: 2,
            name: "omo-computer-helper".to_owned(),
            tty: None,
            host_pid: None,
            session_leader: false,
        };
        ProcessSnapshot {
            processes: vec![helper],
            tty_owners: Vec::new(),
        }
    }
    fn brain_locks(&self) -> Vec<BrainLock> {
        Vec::new()
    }
}

/// Where the self set gets the window's owner from.
type Owner = (Box<dyn Fn() -> Box<dyn ProcessSource>>, HostAdditions);

#[test]
fn a_self_set_window_is_refused_on_every_fake_persona() {
    let owners: [Owner; 3] = [
        (
            Box::new(|| Box::new(OwnProcess::default())),
            HostAdditions {
                pids: vec![4242],
                app_keys: Vec::new(),
            },
        ),
        (
            Box::new(|| Box::new(OwnProcess::default())),
            HostAdditions {
                pids: Vec::new(),
                app_keys: vec!["Notes".to_owned()],
            },
        ),
        (Box::new(|| Box::new(WithHelper)), HostAdditions::default()),
    ];
    for persona in Persona::ALL {
        for (source, additions) in &owners {
            let mut backend = fake(StopPathScript::Live, persona);
            let mut guard = guard(source());
            guard
                .open(StopPolicy::default_for(Transport::Local), additions.clone())
                .expect("open");
            guard.start(backend.stop_listener(), None);
            let refused = admit(&mut guard, &mut backend, &Cell::new(0)).expect_err("self target");
            assert_eq!(
                (refused.refusal.code.wire(), refused.refusal.reason),
                ("ProtectedProcess", Some(Reason::SelfTarget)),
                "{persona:?}"
            );
            assert!(backend.sink().is_empty());
        }
        let mut backend = fake(StopPathScript::Live, persona);
        let mut other = guard(Box::new(OwnProcess::default())).in_world_of(&backend);
        other
            .open(
                StopPolicy::default_for(Transport::Local),
                HostAdditions::default(),
            )
            .expect("open");
        other.start(backend.stop_listener(), None);
        assert_eq!(
            admit(&mut other, &mut backend, &Cell::new(0)),
            Ok(()),
            "{persona:?}: another app is admitted"
        );
    }
}

fn fake_with(pid: u32, self_set: &[u32]) -> FakeBackend {
    let chain = self_set
        .iter()
        .map(u32::to_string)
        .collect::<Vec<_>>()
        .join(",");
    let json = format!(
        r#"{{"windows":[{{"id":"101","title":"t","app":"Notes","pid":{pid},"x":0,"y":0,"width":800,"height":600,"focused":true,"elevated":null}}],"self_set":[{chain}]}}"#
    );
    FakeBackend::new(FakeScenario::from_json(&json).expect("scenario"))
        .with_stop_path(StopPathScript::Live)
}

#[test]
fn every_window_of_a_multi_element_scripted_chain_is_self_target() {
    for pid in [100, 200, 300] {
        let mut backend = fake_with(pid, &[100, 200, 300]);
        let mut guard = guard(Box::new(OwnProcess::default())).in_world_of(&backend);
        guard
            .open(
                StopPolicy::default_for(Transport::Local),
                HostAdditions::default(),
            )
            .expect("open");
        guard.start(backend.stop_listener(), None);
        for member in [100, 200, 300] {
            assert!(
                guard.self_set().contains_pid(member),
                "chain member {member} is in the self set"
            );
        }
        let refused = admit(&mut guard, &mut backend, &Cell::new(0)).expect_err("self target");
        assert_eq!(
            (refused.refusal.code.wire(), refused.refusal.reason),
            ("ProtectedProcess", Some(Reason::SelfTarget)),
            "pid {pid}"
        );
        assert!(backend.sink().is_empty(), "pid {pid}");
    }
}

#[test]
fn an_empty_scripted_chain_admits_even_a_window_on_the_real_pid() {
    let real = std::process::id();
    let mut backend = fake_with(real, &[]);
    let mut guard = guard(Box::new(OwnProcess::default())).in_world_of(&backend);
    guard
        .open(
            StopPolicy::default_for(Transport::Local),
            HostAdditions::default(),
        )
        .expect("open");
    guard.start(backend.stop_listener(), None);
    assert!(
        guard.self_set().is_empty(),
        "no scripted chain: nothing is the engine own"
    );
    assert_eq!(admit(&mut guard, &mut backend, &Cell::new(0)), Ok(()));
    assert!(!backend.sink().is_empty(), "the click reached the sink");
}

#[test]
fn in_world_of_recomputes_the_self_set_immediately() {
    let backend = fake_with(4242, &[100, 200, 300]);
    let guard = guard(Box::new(OwnProcess::default())).in_world_of(&backend);
    for member in [100, 200, 300] {
        assert!(
            guard.self_set().contains_pid(member),
            "chain member {member}"
        );
    }
    assert!(
        !guard.self_set().contains_pid(std::process::id()),
        "the host pid leaves the self set"
    );
}

/// A backend that numbers no processes of its own: the trait default self_chain.
struct HostWorld;

impl Backend for HostWorld {}

#[test]
fn without_a_self_chain_the_guard_keeps_the_host_source() {
    let mut guard = guard(Box::new(OwnProcess::default())).in_world_of(&HostWorld);
    guard
        .open(
            StopPolicy::default_for(Transport::Local),
            HostAdditions::default(),
        )
        .expect("open");
    assert!(
        guard.self_set().contains_pid(std::process::id()),
        "the host source still computes the self set"
    );
}

#[test]
fn a_chain_with_zero_and_repeated_pids_is_sanitized() {
    let source = ScriptedChain {
        chain: vec![0, 100, 200, 100, 0, 300, 200],
    };
    assert_eq!(source.sanitized().chain, vec![100, 200, 300]);
    assert_eq!(source.own_pid(), Some(300));
    let snapshot = source.snapshot();
    let pids: Vec<u32> = snapshot.processes.iter().map(|p| p.pid).collect();
    let ppids: Vec<u32> = snapshot.processes.iter().map(|p| p.ppid).collect();
    assert_eq!(pids, vec![100, 200, 300]);
    assert_eq!(ppids, vec![0, 100, 200]);
    assert!(snapshot.processes[0].session_leader);
    assert!(!snapshot.processes[1].session_leader);
}

#[test]
fn open_refuses_suspended_while_a_marker_is_present() {
    let supervisor = Supervisor::new(
        Box::new(MemoryMarker::present()),
        StopPolicy::default_for(Transport::Local),
    );
    let mut guard = Guard::new(
        supervisor,
        Box::new(OwnProcess::default()),
        Box::new(MonotonicClock::new()),
    );
    let refused = guard
        .open(
            StopPolicy::default_for(Transport::Local),
            HostAdditions::default(),
        )
        .expect_err("stopped");
    assert_eq!(
        (refused.code.wire(), refused.reason),
        ("Suspended", Some(Reason::StopMarker))
    );
    assert!(
        guard.self_set().contains_pid(std::process::id()),
        "the self set is computed before any exec"
    );
}
