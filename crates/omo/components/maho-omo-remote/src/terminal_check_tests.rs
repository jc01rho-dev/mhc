//! The terminal check (5.2) over fake ports only: default deny, steps 1 to 3, and the host list.
//!
//! Source: packages/omo-senpi/src/components/omo-sdk/terminal-check/check.test.ts, one test per
//! upstream case that this port's steps 1 to 3 can reach.

use std::collections::BTreeMap;

use super::{
    AGENT_MARKERS, Caller, ControllingTerminal, ExecutableIdentity, HolderClass, Holders,
    IdentityPlatform, IdentityRule, ProcessNode, ProcessRef, Reason, Refused, TerminalDestination,
    TerminalHost, TerminalHosts, TerminalKind, TerminalPorts, Walk, WalkEnd, WalkEnded,
    classify_terminal, matches_identity, terminal_hosts,
};

fn root_file(path: &str) -> ExecutableIdentity {
    ExecutableIdentity::LinuxFile {
        path: path.to_owned(),
        root_owned: true,
    }
}

fn home_file(path: &str) -> ExecutableIdentity {
    ExecutableIdentity::LinuxFile {
        path: path.to_owned(),
        root_owned: false,
    }
}

fn signed(team_id: &str, bundle_id: &str, verified: bool) -> ExecutableIdentity {
    ExecutableIdentity::DarwinSignature {
        team_id: team_id.to_owned(),
        bundle_id: bundle_id.to_owned(),
        verified,
    }
}

fn node(pid: u32, executable: Option<ExecutableIdentity>, root: bool) -> ProcessNode {
    ProcessNode {
        pid,
        started_at: format!("start-{pid}"),
        executable,
        root,
    }
}

const CALLER: Caller = Caller {
    pid: 4242,
    pgid: 4242,
};

fn shell() -> ProcessNode {
    node(4100, Some(root_file("/usr/bin/bash")), false)
}

fn emulator() -> ExecutableIdentity {
    root_file("/usr/bin/fake-listed-emulator")
}

#[derive(Debug, Clone)]
struct World {
    identity_platform: Option<IdentityPlatform>,
    env: BTreeMap<String, String>,
    terminal: Option<ControllingTerminal>,
    stdio_on_terminal: bool,
    caller_pgid: u32,
    walk: Walk,
    holders: Holders,
    user_manager_pid: Option<u32>,
}

impl World {
    fn listed_emulator() -> Self {
        let mut env = BTreeMap::new();
        env.insert("TERM".to_owned(), "xterm-256color".to_owned());
        Self {
            identity_platform: Some(IdentityPlatform::Linux),
            env,
            terminal: Some(pty()),
            stdio_on_terminal: true,
            caller_pgid: CALLER.pgid,
            walk: Walk::Chain(vec![
                node(CALLER.pid, Some(root_file("/usr/bin/omo-fake")), false),
                shell(),
                node(1, None, true),
            ]),
            holders: Holders::List(vec![node(3000, Some(emulator()), false)]),
            user_manager_pid: None,
        }
    }

    fn virtual_console() -> Self {
        Self {
            terminal: Some(ControllingTerminal {
                tty: "/dev/tty3".to_owned(),
                kind: TerminalKind::VirtualConsole,
                ..pty()
            }),
            holders: Holders::List(Vec::new()),
            ..Self::listed_emulator()
        }
    }
}

fn pty() -> ControllingTerminal {
    ControllingTerminal {
        tty: "/dev/pts/7".to_owned(),
        kind: TerminalKind::Pty,
        foreground_pgid: CALLER.pgid,
        session_id: 4100,
        leader: Some(shell()),
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PortCall {
    ControllingTerminal,
    StdioOnTerminal,
    Walk,
    Holders,
}

struct FakePorts {
    world: World,
    calls: std::rc::Rc<std::cell::RefCell<Vec<PortCall>>>,
}

impl TerminalPorts for FakePorts {
    fn identity_platform(&self) -> Option<IdentityPlatform> {
        self.world.identity_platform
    }
    fn env(&self) -> &BTreeMap<String, String> {
        &self.world.env
    }
    fn uid(&self) -> u32 {
        1000
    }
    fn caller(&self) -> Caller {
        Caller {
            pid: CALLER.pid,
            pgid: self.world.caller_pgid,
        }
    }
    fn controlling_terminal(&self) -> Option<ControllingTerminal> {
        self.calls.borrow_mut().push(PortCall::ControllingTerminal);
        self.world.terminal.clone()
    }
    fn stdio_on_terminal(&self) -> bool {
        self.calls.borrow_mut().push(PortCall::StdioOnTerminal);
        self.world.stdio_on_terminal
    }
    fn walk(&self) -> Walk {
        self.calls.borrow_mut().push(PortCall::Walk);
        self.world.walk.clone()
    }
    fn holders(&self, _terminal: &ControllingTerminal) -> Holders {
        self.calls.borrow_mut().push(PortCall::Holders);
        self.world.holders.clone()
    }
    fn user_manager_pid(&self) -> Option<u32> {
        self.world.user_manager_pid
    }
}

fn hosts() -> TerminalHosts {
    TerminalHosts {
        admitted: vec![
            IdentityRule::LinuxFile {
                path: "/usr/bin/fake-listed-emulator".to_owned(),
            },
            IdentityRule::DarwinSignature {
                team_id: "TEAMFAKE01".to_owned(),
                bundle_id: "com.example.term".to_owned(),
            },
        ],
        product_panes: vec![IdentityRule::LinuxFile {
            path: "/usr/bin/fake-product-pane-host".to_owned(),
        }],
        agent_harnesses: vec![IdentityRule::LinuxFile {
            path: "/usr/bin/fake-agent-harness".to_owned(),
        }],
        refused_classes: terminal_hosts().refused_classes,
    }
}

fn classify(world: World) -> Result<TerminalDestination, Refused> {
    classify_with(world, &hosts())
}

fn classify_with(world: World, hosts: &TerminalHosts) -> Result<TerminalDestination, Refused> {
    let ports = FakePorts {
        world,
        calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
    };
    classify_terminal(&ports, hosts)
}

fn holding(identities: &[Option<ExecutableIdentity>]) -> World {
    World {
        holders: Holders::List(
            identities
                .iter()
                .enumerate()
                .map(|(index, identity)| node(3000 + index as u32, identity.clone(), false))
                .collect(),
        ),
        ..World::listed_emulator()
    }
}

#[test]
fn test_classify_terminal_when_a_listed_emulator_holds_the_pty_and_the_caller_is_in_the_foreground_then_admitted_with_the_holders_identity()
 {
    let destination = classify(World::listed_emulator()).expect("admitted");
    assert_eq!(
        destination,
        TerminalDestination {
            tty: "/dev/pts/7".to_owned(),
            session_id: 4100,
            leader: ProcessRef {
                pid: 4100,
                started_at: "start-4100".to_owned(),
            },
            host: TerminalHost::Process {
                identity: "linux_file:/usr/bin/fake-listed-emulator".to_owned(),
                pid: 3000,
                started_at: "start-3000".to_owned(),
            },
            walk_ended_at: Some(WalkEnded {
                pid: 1,
                started_at: "start-1".to_owned(),
                by: WalkEnd::Root,
            }),
            uid: 1000,
        }
    );
}

#[test]
fn test_classify_terminal_when_a_macos_emulator_has_a_verified_listed_signature_then_admitted() {
    let world = World {
        identity_platform: Some(IdentityPlatform::Darwin),
        holders: Holders::List(vec![node(
            3000,
            Some(signed("TEAMFAKE01", "com.example.term", true)),
            false,
        )]),
        ..World::listed_emulator()
    };
    assert!(classify(world).is_ok());
}

#[test]
fn test_classify_terminal_when_the_virtual_console_has_no_holder_then_admitted_as_the_console() {
    let destination = classify_with(World::virtual_console(), &terminal_hosts()).expect("admitted");
    assert_eq!(destination.host, TerminalHost::VirtualConsole);
    assert_eq!(destination.tty, "/dev/tty3");
}

#[test]
fn test_classify_terminal_when_one_row_per_step_does_not_hold_then_refused_at_that_step() {
    let rows: Vec<(&str, World, u8, Reason, Option<HolderClass>)> = vec![
        (
            "no controlling terminal",
            World {
                terminal: None,
                ..World::listed_emulator()
            },
            1,
            Reason::NoControllingTerminal,
            None,
        ),
        (
            "standard output captured (a pipe, a file, a tool runner)",
            World {
                stdio_on_terminal: false,
                ..World::listed_emulator()
            },
            1,
            Reason::NoControllingTerminal,
            None,
        ),
        (
            "a background process group",
            World {
                caller_pgid: CALLER.pgid + 1,
                ..World::listed_emulator()
            },
            1,
            Reason::NotForeground,
            None,
        ),
        (
            "a serial console",
            World {
                terminal: Some(ControllingTerminal {
                    tty: "/dev/ttyS0".to_owned(),
                    kind: TerminalKind::Serial,
                    ..pty()
                }),
                holders: Holders::List(Vec::new()),
                ..World::listed_emulator()
            },
            3,
            Reason::SerialConsole,
            None,
        ),
        (
            "a terminal device of no known kind",
            World {
                terminal: Some(ControllingTerminal {
                    tty: "/dev/ttyX".to_owned(),
                    kind: TerminalKind::Other,
                    ..pty()
                }),
                ..World::listed_emulator()
            },
            3,
            Reason::HolderUnreadable,
            None,
        ),
        (
            "a pty with no visible holder",
            World {
                holders: Holders::List(Vec::new()),
                ..World::listed_emulator()
            },
            3,
            Reason::HolderUnreadable,
            None,
        ),
        (
            "holders that cannot be enumerated",
            World {
                holders: Holders::Unreadable,
                ..World::listed_emulator()
            },
            3,
            Reason::HolderUnreadable,
            None,
        ),
        (
            "a holder whose executable cannot be read",
            holding(&[Some(emulator()), None]),
            3,
            Reason::HolderUnreadable,
            None,
        ),
        (
            "a pane of the product's own terminal host",
            holding(&[Some(root_file("/usr/bin/fake-product-pane-host"))]),
            3,
            Reason::HolderUnlisted,
            Some(HolderClass::ProductPane),
        ),
        (
            "a multiplexer (tmux)",
            holding(&[Some(root_file("/usr/bin/tmux"))]),
            3,
            Reason::HolderUnlisted,
            Some(HolderClass::Multiplexer),
        ),
        (
            "our own pane and a multiplexer both visible",
            holding(&[
                Some(root_file("/usr/bin/tmux")),
                Some(root_file("/usr/bin/fake-product-pane-host")),
            ]),
            3,
            Reason::HolderUnlisted,
            Some(HolderClass::ProductPane),
        ),
        (
            "a remote login",
            World {
                terminal: Some(ControllingTerminal {
                    leader: Some(node(
                        4100,
                        Some(root_file("/usr/bin/fake-emulator-named-leader")),
                        false,
                    )),
                    ..pty()
                }),
                ..holding(&[Some(root_file("/usr/sbin/sshd"))])
            },
            3,
            Reason::HolderUnlisted,
            Some(HolderClass::RemoteLogin),
        ),
        (
            "a tool runner's pseudo-terminal",
            holding(&[Some(home_file("/home/u/.bun/bin/bun"))]),
            3,
            Reason::HolderUnlisted,
            Some(HolderClass::Unlisted),
        ),
        (
            "one listed and one unlisted visible holder",
            holding(&[Some(emulator()), Some(home_file("/home/u/bin/watcher"))]),
            3,
            Reason::HolderUnlisted,
            Some(HolderClass::Unlisted),
        ),
        (
            "a listed emulator's path installed under the user's home",
            holding(&[Some(home_file("/usr/bin/fake-listed-emulator"))]),
            3,
            Reason::HolderUnlisted,
            Some(HolderClass::Unlisted),
        ),
        (
            "Windows",
            World {
                identity_platform: None,
                ..World::listed_emulator()
            },
            3,
            Reason::PlatformUnsupported,
            None,
        ),
    ];
    for (name, world, step, reason, holder_class) in rows {
        assert_eq!(
            classify(world),
            Err(Refused {
                step,
                reason,
                holder_class
            }),
            "{name}"
        );
    }
}

#[test]
fn test_classify_terminal_when_an_agent_marker_is_set_even_empty_then_refused_before_any_port_past_the_environment()
 {
    for marker in AGENT_MARKERS {
        let mut env = BTreeMap::new();
        env.insert(marker.to_owned(), String::new());
        let ports = FakePorts {
            world: World {
                env,
                ..World::listed_emulator()
            },
            calls: std::rc::Rc::new(std::cell::RefCell::new(Vec::new())),
        };
        assert_eq!(
            classify_terminal(&ports, &hosts()),
            Err(Refused {
                step: 2,
                reason: Reason::AgentMarker,
                holder_class: None
            })
        );
        assert!(!ports.calls.borrow().contains(&PortCall::Holders));
    }
}

#[test]
fn test_classify_terminal_when_an_agent_harness_is_on_the_walk_then_refused_at_step_two() {
    let world = World {
        walk: Walk::Chain(vec![
            node(CALLER.pid, Some(root_file("/usr/bin/omo-fake")), false),
            node(99, Some(root_file("/usr/bin/fake-agent-harness")), false),
            node(1, Some(root_file("/sbin/init")), true),
        ]),
        ..World::listed_emulator()
    };
    assert_eq!(
        classify(world),
        Err(Refused {
            step: 2,
            reason: Reason::AgentHarnessOnWalk,
            holder_class: None
        })
    );
}

#[test]
fn test_classify_terminal_when_the_walk_is_unreadable_or_has_an_unreadable_ancestor_then_walk_unreadable()
 {
    for world in [
        World {
            walk: Walk::Unreadable,
            ..World::listed_emulator()
        },
        World {
            walk: Walk::Chain(vec![
                node(CALLER.pid, Some(root_file("/usr/bin/omo-fake")), false),
                node(1, None, false),
            ]),
            ..World::listed_emulator()
        },
    ] {
        assert_eq!(
            classify(world),
            Err(Refused {
                step: 2,
                reason: Reason::WalkUnreadable,
                holder_class: None
            })
        );
    }
}

#[test]
fn test_classify_terminal_when_a_root_login_ancestor_is_unreadable_then_the_walk_ends_there_and_the_emulator_is_admitted()
 {
    let world = World {
        walk: Walk::Chain(vec![
            node(CALLER.pid, Some(root_file("/usr/bin/omo-fake")), false),
            node(3900, None, true),
            node(1, None, true),
        ]),
        ..World::listed_emulator()
    };
    let destination = classify(world).expect("admitted");
    assert_eq!(
        destination.walk_ended_at,
        Some(WalkEnded {
            pid: 3900,
            started_at: "start-3900".to_owned(),
            by: WalkEnd::Root,
        })
    );
}

#[test]
fn test_classify_terminal_when_the_users_system_manager_is_the_main_pid_and_a_child_of_pid_one_then_the_walk_ends_there()
 {
    let world = World {
        walk: Walk::Chain(vec![
            node(CALLER.pid, Some(root_file("/usr/bin/omo-fake")), false),
            node(3000, Some(emulator()), false),
            node(3800, None, false),
            node(1, None, true),
        ]),
        user_manager_pid: Some(3800),
        ..World::listed_emulator()
    };
    let destination = classify(world).expect("admitted");
    assert_eq!(
        destination.walk_ended_at,
        Some(WalkEnded {
            pid: 3800,
            started_at: "start-3800".to_owned(),
            by: WalkEnd::UserManager,
        })
    );
}

#[test]
fn test_classify_terminal_when_an_unreadable_process_is_not_the_main_pid_then_walk_unreadable() {
    let world = World {
        walk: Walk::Chain(vec![
            node(CALLER.pid, Some(root_file("/usr/bin/omo-fake")), false),
            node(3000, Some(emulator()), false),
            node(3801, None, false),
            node(1, None, true),
        ]),
        user_manager_pid: Some(3800),
        ..World::listed_emulator()
    };
    assert_eq!(
        classify(world),
        Err(Refused {
            step: 2,
            reason: Reason::WalkUnreadable,
            holder_class: None
        })
    );
}

#[test]
fn test_classify_terminal_when_a_macos_emulators_signature_does_not_verify_then_refused_as_unlisted()
 {
    let world = World {
        identity_platform: Some(IdentityPlatform::Darwin),
        holders: Holders::List(vec![node(
            3000,
            Some(signed("TEAMFAKE01", "com.example.term", false)),
            false,
        )]),
        ..World::listed_emulator()
    };
    assert_eq!(
        classify(world),
        Err(Refused {
            step: 3,
            reason: Reason::HolderUnlisted,
            holder_class: Some(HolderClass::Unlisted)
        })
    );
}

#[test]
fn test_classify_terminal_when_the_shipped_list_names_no_linux_host_then_an_unknown_emulator_is_platform_unsupported()
 {
    // Row 64 ships no listed host (the Linux and macOS lists are rows 40/58), so no emulator can be
    // admitted on Linux yet: "not available on this platform", not "not on the list".
    assert_eq!(
        classify_with(World::listed_emulator(), &terminal_hosts()),
        Err(Refused {
            step: 3,
            reason: Reason::PlatformUnsupported,
            holder_class: None
        })
    );
}

#[test]
fn test_classify_terminal_when_macos_has_no_macos_host_listed_then_an_unknown_terminal_is_platform_unsupported()
 {
    let hosts = TerminalHosts {
        admitted: hosts()
            .admitted
            .into_iter()
            .filter(|rule| matches!(rule, IdentityRule::LinuxFile { .. }))
            .collect(),
        ..hosts()
    };
    let world = World {
        identity_platform: Some(IdentityPlatform::Darwin),
        holders: Holders::List(vec![node(
            3000,
            Some(signed("TEAMOTHER1", "com.example.other", true)),
            false,
        )]),
        ..World::listed_emulator()
    };
    assert_eq!(
        classify_with(world, &hosts),
        Err(Refused {
            step: 3,
            reason: Reason::PlatformUnsupported,
            holder_class: None
        })
    );
}

#[test]
fn test_classify_terminal_when_no_host_is_listed_and_our_own_pane_holds_the_terminal_then_still_product_pane()
 {
    let hosts = TerminalHosts {
        admitted: Vec::new(),
        ..hosts()
    };
    assert_eq!(
        classify_with(
            holding(&[Some(root_file("/usr/bin/fake-product-pane-host"))]),
            &hosts
        ),
        Err(Refused {
            step: 3,
            reason: Reason::HolderUnlisted,
            holder_class: Some(HolderClass::ProductPane)
        })
    );
}

#[test]
fn test_matches_identity_when_admitting_then_a_listed_path_must_also_be_root_owned() {
    let rule = IdentityRule::LinuxFile {
        path: "/usr/bin/kitty".to_owned(),
    };
    assert!(matches_identity(&rule, &root_file("/usr/bin/kitty"), true));
    assert!(!matches_identity(&rule, &home_file("/usr/bin/kitty"), true));
    // Informative classification does not require the trust property.
    assert!(matches_identity(&rule, &home_file("/usr/bin/kitty"), false));
}
