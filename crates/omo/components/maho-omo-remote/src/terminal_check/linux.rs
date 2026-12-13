//! The terminal check's Linux ports: `/proc` only.
//!
//! Upstream: packages/omo-senpi/src/components/omo-sdk/terminal-check/os/linux.ts (omo v5.1.90). A
//! value that cannot be read is answered as unreadable, never guessed, so the check refuses
//! (default deny). What a same-user process hides from `/proc` is invisible here; that is the
//! residual of security design 2.4, not a gap in this reader.

use std::collections::BTreeMap;
use std::fs;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use super::{
    Caller, ControllingTerminal, ExecutableIdentity, Holders, IdentityPlatform, ProcessNode,
    TerminalKind, TerminalPorts, Walk,
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct Stat {
    ppid: u32,
    pgrp: u32,
    session: u32,
    tty_nr: u64,
    tpgid: u32,
}

fn read_stat(pid: &str) -> Option<Stat> {
    parse_stat(&fs::read_to_string(format!("/proc/{pid}/stat")).ok()?)
}

fn parse_stat(text: &str) -> Option<Stat> {
    // The command name may hold spaces and parentheses; the fields after the last ")" are fixed.
    let fields: Vec<&str> = text.get(text.rfind(')')? + 2..)?.split(' ').collect();
    let number = |index: usize| fields.get(index)?.parse::<u64>().ok();
    Some(Stat {
        ppid: u32::try_from(number(1)?).ok()?,
        pgrp: u32::try_from(number(2)?).ok()?,
        session: u32::try_from(number(3)?).ok()?,
        tty_nr: number(4)?,
        tpgid: u32::try_from(number(5)?).ok()?,
    })
}

/// The kernel's device number encoding (`new_encode_dev`), as `tty_nr` and `st_rdev` both use it.
fn major_of(device: u64) -> u64 {
    (device >> 8) & 0xfff
}

fn minor_of(device: u64) -> u64 {
    (device & 0xff) | ((device >> 12) & 0xfff00)
}

const SERIAL_MAJORS: [u64; 3] = [188, 204, 229];

fn terminal_of(tty_nr: u64) -> (String, TerminalKind) {
    let major = major_of(tty_nr);
    let minor = minor_of(tty_nr);
    if (136..=143).contains(&major) {
        (
            format!("/dev/pts/{}", (major - 136) * 256 + minor),
            TerminalKind::Pty,
        )
    } else if major == 4 && (1..=63).contains(&minor) {
        (format!("/dev/tty{minor}"), TerminalKind::VirtualConsole)
    } else if (major == 4 && minor >= 64) || SERIAL_MAJORS.contains(&major) {
        (format!("serial:{major}:{minor}"), TerminalKind::Serial)
    } else {
        (format!("device:{major}:{minor}"), TerminalKind::Other)
    }
}

fn root_owned_chain(path: &Path) -> bool {
    let mut current = path;
    loop {
        let Ok(entry) = fs::metadata(current) else {
            return false;
        };
        if entry.uid() != 0 || entry.mode() & 0o022 != 0 {
            return false;
        }
        let Some(parent) = current.parent() else {
            return true;
        };
        current = parent;
    }
}

fn executable_of(pid: u32) -> Option<ExecutableIdentity> {
    let path = fs::read_link(format!("/proc/{pid}/exe")).ok()?;
    let text = path.to_string_lossy();
    if text.ends_with(" (deleted)") {
        return None;
    }
    Some(ExecutableIdentity::LinuxFile {
        root_owned: root_owned_chain(&path),
        path: text.into_owned(),
    })
}

/// Real and effective uid both 0, from the `Uid:` line of `/proc/<pid>/status`; anything unreadable is not root.
fn runs_as_root(pid: u32) -> bool {
    let Ok(status) = fs::read_to_string(format!("/proc/{pid}/status")) else {
        return false;
    };
    let uids: Vec<&str> = status
        .lines()
        .find_map(|line| line.strip_prefix("Uid:"))
        .map(|rest| rest.split_whitespace().collect())
        .unwrap_or_default();
    uids.first() == Some(&"0") && uids.get(1) == Some(&"0")
}

fn process_node(pid: u32) -> Option<ProcessNode> {
    let started_at = memory_core::locks::process_identity::get_process_start_identity(pid)?;
    Some(ProcessNode {
        pid,
        started_at,
        executable: executable_of(pid),
        root: runs_as_root(pid),
    })
}

fn own_tty_nr() -> Option<u64> {
    read_stat("self")
        .map(|own| own.tty_nr)
        .filter(|tty| *tty != 0)
}

fn descriptor_device(fd: u32) -> Option<u64> {
    let entry = fs::metadata(format!("/proc/self/fd/{fd}")).ok()?;
    entry.file_type().is_char_device().then_some(entry.rdev())
}

/// The pty numbers whose master side `pid` holds, from each ptmx descriptor's `tty-index`.
fn masters_held_by(pid: u32) -> Option<Vec<u64>> {
    let entries = fs::read_dir(format!("/proc/{pid}/fd")).ok()?;
    let mut held = Vec::new();
    for entry in entries.flatten() {
        let Ok(target) = fs::read_link(entry.path()) else {
            continue;
        };
        let target = target.to_string_lossy();
        if target != "/dev/ptmx" && target != "/dev/pts/ptmx" {
            continue;
        }
        let fd = entry.file_name();
        let Ok(info) = fs::read_to_string(format!("/proc/{pid}/fdinfo/{}", fd.to_string_lossy()))
        else {
            continue;
        };
        if let Some(index) = info.lines().find_map(|line| {
            line.strip_prefix("tty-index:")
                .and_then(|rest| rest.trim().parse::<u64>().ok())
        }) {
            held.push(index);
        }
    }
    Some(held)
}

fn walk_from(mut pid: u32) -> Walk {
    let mut nodes = Vec::new();
    while pid > 0 {
        let Some(entry) = read_stat(&pid.to_string()) else {
            return Walk::Unreadable;
        };
        let Some(node) = process_node(pid) else {
            return Walk::Unreadable;
        };
        nodes.push(node);
        pid = entry.ppid;
    }
    Walk::Chain(nodes)
}

fn holders_of(terminal: &ControllingTerminal) -> Holders {
    if terminal.kind != TerminalKind::Pty {
        return Holders::List(Vec::new());
    }
    let Some(number) = terminal
        .tty
        .strip_prefix("/dev/pts/")
        .and_then(|rest| rest.parse::<u64>().ok())
    else {
        return Holders::Unreadable;
    };
    let Ok(entries) = fs::read_dir("/proc") else {
        return Holders::Unreadable;
    };
    let mut holders = Vec::new();
    for entry in entries.flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        // A descriptor table this user cannot read is invisible here (security design 2.4, residual 1).
        if !masters_held_by(pid).is_some_and(|held| held.contains(&number)) {
            continue;
        }
        holders.push(process_node(pid).unwrap_or(ProcessNode {
            pid,
            started_at: "unreadable".to_owned(),
            executable: None,
            root: false,
        }));
    }
    Holders::List(holders)
}

/// The Linux ports of this process.
#[derive(Debug, Clone)]
pub struct LinuxPorts {
    env: BTreeMap<String, String>,
    uid: u32,
    caller: Caller,
}

impl LinuxPorts {
    pub fn new() -> Self {
        let own = read_stat("self");
        Self {
            env: super::environment(),
            // std has no getuid; /proc/self is this process's entry, so its owner is this uid.
            uid: fs::metadata("/proc/self").map_or(u32::MAX, |entry| entry.uid()),
            caller: Caller {
                pid: std::process::id(),
                pgid: own.map_or(0, |stat| stat.pgrp),
            },
        }
    }
}

impl Default for LinuxPorts {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalPorts for LinuxPorts {
    fn identity_platform(&self) -> Option<IdentityPlatform> {
        Some(IdentityPlatform::Linux)
    }

    fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }

    fn uid(&self) -> u32 {
        self.uid
    }

    fn caller(&self) -> Caller {
        self.caller
    }

    fn controlling_terminal(&self) -> Option<ControllingTerminal> {
        let own = read_stat("self")?;
        if own.tty_nr == 0 {
            return None;
        }
        let (tty, kind) = terminal_of(own.tty_nr);
        Some(ControllingTerminal {
            tty,
            kind,
            foreground_pgid: own.tpgid,
            session_id: own.session,
            leader: process_node(own.session),
        })
    }

    fn stdio_on_terminal(&self) -> bool {
        let Some(tty_nr) = own_tty_nr() else {
            return false;
        };
        descriptor_device(0) == Some(tty_nr) && descriptor_device(1) == Some(tty_nr)
    }

    fn walk(&self) -> Walk {
        walk_from(std::process::id())
    }

    fn holders(&self, terminal: &ControllingTerminal) -> Holders {
        holders_of(terminal)
    }

    fn user_manager_pid(&self) -> Option<u32> {
        // Asked of the system manager over D-Bus by `systemctl` upstream, under a 5 s timeout. This
        // port has no bounded child runner, so it answers `None`: the walk then does not end at the
        // manager and the check refuses rather than admitting.
        None
    }
}
