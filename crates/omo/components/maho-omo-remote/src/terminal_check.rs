// allow: SIZE_OK - one default-deny decision machine with its host lists, ported from one upstream directory.
//! The one terminal check of the security design (5.2) for the calls whose principal line admits a
//! person only on an admitted terminal: `account.credentials.handOver`, `sync.enable` and
//! `sync.recover`.
//!
//! Upstream: packages/omo-senpi/src/components/omo-sdk/terminal-check/{check.ts,hosts.ts,ports.ts,
//! os/linux.ts,os/index.ts} (omo v5.1.90, PR #15556). Default deny: a terminal is admitted only
//! when every step holds, and the first step that does not hold answers. Steps 1 to 3 (whether the
//! calling process's terminal is an admitted one, from non-secret OS state only) are ported;
//! steps 4 and 5 (the confirmation code and the one display) need a terminal I/O port that has no
//! caller here yet, so they are not. Nothing calls this check yet.
//!
//! macOS and Windows have no definition of executable identity here (5.2, section 11), so their
//! ports answer `None` for the platform and the check refuses `platform_unsupported` before
//! anything else is read, exactly like upstream's unsupported branch. The Linux ports are in
//! `terminal_check/linux.rs`.

use std::collections::BTreeMap;

/// This platform's notion of executable identity; `None` where it has none, so nothing is admitted.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IdentityPlatform {
    Linux,
    Darwin,
}

/// Executable identity as 5.2 step 3 defines it, per platform.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExecutableIdentity {
    LinuxFile {
        path: String,
        /// The file and every parent directory are owned by root and writable by nobody else.
        root_owned: bool,
    },
    DarwinSignature {
        team_id: String,
        bundle_id: String,
        /// The code signature was verified against the running process.
        verified: bool,
    },
}

/// One process the check reads: its start identity, so a reused pid is never mistaken for it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessNode {
    pub pid: u32,
    pub started_at: String,
    /// `None` when the executable cannot be read.
    pub executable: Option<ExecutableIdentity>,
    /// Real and effective uid are both 0, read from the process's status, never inferred.
    pub root: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminalKind {
    Pty,
    VirtualConsole,
    Serial,
    Other,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ControllingTerminal {
    pub tty: String,
    pub kind: TerminalKind,
    pub foreground_pgid: u32,
    pub session_id: u32,
    /// The session leader, or `None` when it cannot be read.
    pub leader: Option<ProcessNode>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Caller {
    pub pid: u32,
    pub pgid: u32,
}

/// The caller and its ancestors, nearest first, or `Unreadable` when the chain itself cannot be read.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Walk {
    Chain(Vec<ProcessNode>),
    Unreadable,
}

/// Every visible process holding the master side of a terminal, or `Unreadable` when they cannot be enumerated.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Holders {
    List(Vec<ProcessNode>),
    Unreadable,
}

/// Steps 1 to 3: the OS, read only through these ports. No port reads a credential store.
pub trait TerminalPorts {
    /// `None` where this platform has no definition of executable identity, so nothing is admitted.
    fn identity_platform(&self) -> Option<IdentityPlatform>;
    fn env(&self) -> &BTreeMap<String, String>;
    fn uid(&self) -> u32;
    fn caller(&self) -> Caller;
    /// `None` when the process has no controlling terminal.
    fn controlling_terminal(&self) -> Option<ControllingTerminal>;
    /// Whether standard input and standard output are both the controlling terminal.
    fn stdio_on_terminal(&self) -> bool;
    fn walk(&self) -> Walk;
    fn holders(&self, terminal: &ControllingTerminal) -> Holders;
    /// The MainPID the system manager reports for this user's `user@<uid>.service`, or `None`.
    fn user_manager_pid(&self) -> Option<u32>;
}

/// The real ports for this process: Linux reads `/proc`; every other platform is the default deny.
pub fn real_terminal_ports() -> Box<dyn TerminalPorts> {
    target_ports()
}

#[cfg(target_os = "linux")]
fn target_ports() -> Box<dyn TerminalPorts> {
    Box::new(linux::LinuxPorts::new())
}

#[cfg(not(target_os = "linux"))]
fn target_ports() -> Box<dyn TerminalPorts> {
    Box::new(UnsupportedPorts::new())
}

/// Ports of a platform this check cannot read: it answers `platform_unsupported` before anything else.
#[derive(Debug, Clone)]
pub struct UnsupportedPorts {
    env: BTreeMap<String, String>,
}

impl UnsupportedPorts {
    pub fn new() -> Self {
        Self { env: environment() }
    }
}

impl Default for UnsupportedPorts {
    fn default() -> Self {
        Self::new()
    }
}

impl TerminalPorts for UnsupportedPorts {
    fn identity_platform(&self) -> Option<IdentityPlatform> {
        None
    }
    fn env(&self) -> &BTreeMap<String, String> {
        &self.env
    }
    fn uid(&self) -> u32 {
        u32::MAX
    }
    fn caller(&self) -> Caller {
        Caller {
            pid: std::process::id(),
            pgid: 0,
        }
    }
    fn controlling_terminal(&self) -> Option<ControllingTerminal> {
        None
    }
    fn stdio_on_terminal(&self) -> bool {
        false
    }
    fn walk(&self) -> Walk {
        Walk::Unreadable
    }
    fn holders(&self, _terminal: &ControllingTerminal) -> Holders {
        Holders::Unreadable
    }
    fn user_manager_pid(&self) -> Option<u32> {
        None
    }
}

/// This process's environment; a non-unicode value is kept lossily, never a panic.
fn environment() -> BTreeMap<String, String> {
    std::env::vars_os()
        .map(|(name, value)| {
            (
                name.to_string_lossy().into_owned(),
                value.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Who may hold an admitted terminal (5.2 step 3 and "By terminal host"), matched by executable
/// identity, never by process name or environment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum IdentityRule {
    LinuxFile { path: String },
    DarwinSignature { team_id: String, bundle_id: String },
}

/// Why a holder that is not admitted was refused. Informative only: admission depends on the admitted list alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolderClass {
    ProductPane,
    Multiplexer,
    RemoteLogin,
    EditorTerminal,
    Unlisted,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClassifiedRule {
    pub rule: IdentityRule,
    pub class: HolderClass,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalHosts {
    pub admitted: Vec<IdentityRule>,
    pub product_panes: Vec<IdentityRule>,
    pub agent_harnesses: Vec<IdentityRule>,
    pub refused_classes: Vec<ClassifiedRule>,
}

fn linux(path: &str) -> IdentityRule {
    IdentityRule::LinuxFile {
        path: path.to_owned(),
    }
}

/// The host lists as the security record has them: the admitted list is empty, so every emulator is
/// refused and only the kernel's virtual console is admitted (the Linux and macOS host lists are
/// recorded by the rows that add them).
pub fn terminal_hosts() -> TerminalHosts {
    TerminalHosts {
        admitted: Vec::new(),
        product_panes: Vec::new(),
        agent_harnesses: Vec::new(),
        refused_classes: vec![
            ClassifiedRule {
                rule: linux("/usr/bin/tmux"),
                class: HolderClass::Multiplexer,
            },
            ClassifiedRule {
                rule: linux("/usr/bin/screen"),
                class: HolderClass::Multiplexer,
            },
            ClassifiedRule {
                rule: linux("/usr/bin/zellij"),
                class: HolderClass::Multiplexer,
            },
            ClassifiedRule {
                rule: linux("/usr/sbin/sshd"),
                class: HolderClass::RemoteLogin,
            },
            ClassifiedRule {
                rule: linux("/usr/lib/openssh/sshd-session"),
                class: HolderClass::RemoteLogin,
            },
            ClassifiedRule {
                rule: linux("/usr/bin/mosh-server"),
                class: HolderClass::RemoteLogin,
            },
        ],
    }
}

/// The 5.1 agent session markers, by presence with any value (empty included); never a prefix match.
pub const AGENT_MARKERS: [&str; 3] = ["PI_CODING_AGENT", "AI_AGENT", "CI"];

pub fn agent_marker_set(env: &BTreeMap<String, String>) -> bool {
    AGENT_MARKERS.iter().any(|name| env.contains_key(*name))
}

/// Whether `identity` is the one `rule` names; `admitting` also requires the identity to be trustworthy as listed.
pub fn matches_identity(
    rule: &IdentityRule,
    identity: &ExecutableIdentity,
    admitting: bool,
) -> bool {
    match (rule, identity) {
        (
            IdentityRule::LinuxFile { path },
            ExecutableIdentity::LinuxFile {
                path: actual,
                root_owned,
            },
        ) => path == actual && (!admitting || *root_owned),
        (
            IdentityRule::DarwinSignature { team_id, bundle_id },
            ExecutableIdentity::DarwinSignature {
                team_id: actual_team,
                bundle_id: actual_bundle,
                verified,
            },
        ) => team_id == actual_team && bundle_id == actual_bundle && (!admitting || *verified),
        _ => false,
    }
}

pub fn identity_label(identity: &ExecutableIdentity) -> String {
    match identity {
        ExecutableIdentity::LinuxFile { path, .. } => format!("linux_file:{path}"),
        ExecutableIdentity::DarwinSignature {
            team_id, bundle_id, ..
        } => format!("darwin_signature:{team_id}/{bundle_id}"),
    }
}

/// The step of 5.2 that refused, and why.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reason {
    NoControllingTerminal,
    NotForeground,
    AgentMarker,
    AgentHarnessOnWalk,
    WalkUnreadable,
    HolderUnlisted,
    HolderUnreadable,
    SerialConsole,
    PlatformUnsupported,
}

impl Reason {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::NoControllingTerminal => "no_controlling_terminal",
            Self::NotForeground => "not_foreground",
            Self::AgentMarker => "agent_marker",
            Self::AgentHarnessOnWalk => "agent_harness_on_walk",
            Self::WalkUnreadable => "walk_unreadable",
            Self::HolderUnlisted => "holder_unlisted",
            Self::HolderUnreadable => "holder_unreadable",
            Self::SerialConsole => "serial_console",
            Self::PlatformUnsupported => "platform_unsupported",
        }
    }
}

/// A refusal: default deny, with the first step that did not hold.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Refused {
    pub step: u8,
    pub reason: Reason,
    pub holder_class: Option<HolderClass>,
}

fn refuse(step: u8, reason: Reason, holder_class: Option<HolderClass>) -> Refused {
    Refused {
        step,
        reason,
        holder_class,
    }
}

/// Where a value would go, by identity (5.2's terminal destination), never the value.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TerminalDestination {
    pub tty: String,
    pub session_id: u32,
    pub leader: ProcessRef,
    pub host: TerminalHost,
    /// The ancestor that ended step 2's walk and why, or `None` when the walk reached the top with neither.
    pub walk_ended_at: Option<WalkEnded>,
    pub uid: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProcessRef {
    pub pid: u32,
    pub started_at: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TerminalHost {
    VirtualConsole,
    Process {
        identity: String,
        pid: u32,
        started_at: String,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WalkEnded {
    pub pid: u32,
    pub started_at: String,
    pub by: WalkEnd,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalkEnd {
    Root,
    UserManager,
}

fn holder_class(executable: &ExecutableIdentity, hosts: &TerminalHosts) -> HolderClass {
    if hosts
        .product_panes
        .iter()
        .any(|rule| matches_identity(rule, executable, false))
    {
        return HolderClass::ProductPane;
    }
    hosts
        .refused_classes
        .iter()
        .find(|entry| matches_identity(&entry.rule, executable, false))
        .map(|entry| entry.class)
        .unwrap_or(HolderClass::Unlisted)
}

/// Steps 1 to 3: whether the calling process's terminal is an admitted one, from non-secret OS
/// state only. `Ok` is an admission, `Err` the first step that refused.
pub fn classify_terminal(
    ports: &dyn TerminalPorts,
    hosts: &TerminalHosts,
) -> Result<TerminalDestination, Refused> {
    let Some(platform) = ports.identity_platform() else {
        return Err(refuse(3, Reason::PlatformUnsupported, None));
    };

    let Some(terminal) = ports.controlling_terminal() else {
        return Err(refuse(1, Reason::NoControllingTerminal, None));
    };
    if !ports.stdio_on_terminal() {
        return Err(refuse(1, Reason::NoControllingTerminal, None));
    }
    if terminal.foreground_pgid != ports.caller().pgid {
        return Err(refuse(1, Reason::NotForeground, None));
    }

    if agent_marker_set(ports.env()) {
        return Err(refuse(2, Reason::AgentMarker, None));
    }
    let chain = match ports.walk() {
        Walk::Chain(chain) => chain,
        Walk::Unreadable => return Err(refuse(2, Reason::WalkUnreadable, None)),
    };
    // The walk ends at the first ancestor whose real and effective uid are both 0 (root is outside
    // what this check defends), and at the user's own system manager, identified only by the
    // MainPID the system manager reports for `user@<uid>.service` and by having pid 1 as its parent.
    let manager_pid = if chain
        .iter()
        .any(|node| node.executable.is_none() && !node.root)
    {
        ports.user_manager_pid()
    } else {
        None
    };
    let boundary = chain.iter().enumerate().position(|(index, node)| {
        index > 0
            && (node.root
                || (Some(node.pid) == manager_pid
                    && chain.get(index + 1).is_some_and(|next| next.pid == 1)))
    });
    let (walk, ended) = match boundary {
        Some(index) => (&chain[..index], chain.get(index)),
        None => (&chain[..], None),
    };
    let walk_ended_at = ended.map(|node| WalkEnded {
        pid: node.pid,
        started_at: node.started_at.clone(),
        by: if node.root {
            WalkEnd::Root
        } else {
            WalkEnd::UserManager
        },
    });
    let harness = walk.iter().any(|node| {
        node.executable.as_ref().is_some_and(|executable| {
            hosts
                .agent_harnesses
                .iter()
                .any(|rule| matches_identity(rule, executable, false))
        })
    });
    if harness {
        return Err(refuse(2, Reason::AgentHarnessOnWalk, None));
    }
    if walk.iter().any(|node| node.executable.is_none()) {
        return Err(refuse(2, Reason::WalkUnreadable, None));
    }

    if terminal.kind == TerminalKind::Serial {
        return Err(refuse(3, Reason::SerialConsole, None));
    }
    let Some(leader) = terminal.leader.as_ref() else {
        return Err(refuse(3, Reason::HolderUnreadable, None));
    };
    if terminal.kind == TerminalKind::Other {
        return Err(refuse(3, Reason::HolderUnreadable, None));
    }
    let leader = ProcessRef {
        pid: leader.pid,
        started_at: leader.started_at.clone(),
    };
    let admit = |host: TerminalHost| TerminalDestination {
        tty: terminal.tty.clone(),
        session_id: terminal.session_id,
        leader: leader.clone(),
        host,
        walk_ended_at: walk_ended_at.clone(),
        uid: ports.uid(),
    };

    let holders = match ports.holders(&terminal) {
        Holders::List(holders) => holders,
        Holders::Unreadable => return Err(refuse(3, Reason::HolderUnreadable, None)),
    };
    if terminal.kind == TerminalKind::VirtualConsole
        && platform == IdentityPlatform::Linux
        && holders.is_empty()
    {
        return Ok(admit(TerminalHost::VirtualConsole));
    }
    // A pty whose holder is not visible cannot be shown to be held by a listed host (default deny).
    if holders.is_empty() {
        return Err(refuse(3, Reason::HolderUnreadable, None));
    }
    let mut readable: Vec<(ProcessNode, ExecutableIdentity)> = Vec::with_capacity(holders.len());
    for holder in holders {
        let Some(executable) = holder.executable.clone() else {
            return Err(refuse(3, Reason::HolderUnreadable, None));
        };
        readable.push((holder, executable));
    }
    let classes: Vec<HolderClass> = readable
        .iter()
        .filter(|(_, executable)| {
            !hosts
                .admitted
                .iter()
                .any(|rule| matches_identity(rule, executable, true))
        })
        .map(|(_, executable)| holder_class(executable, hosts))
        .collect();
    if !classes.is_empty() {
        // One of our own panes is refused as such on every platform: it is never held for the shipped CLI.
        if classes.contains(&HolderClass::ProductPane) {
            return Err(refuse(
                3,
                Reason::HolderUnlisted,
                Some(HolderClass::ProductPane),
            ));
        }
        // While this platform has no listed host at all, no terminal there can be admitted: that is
        // "not available on this platform yet", not "your terminal is not on the list".
        let rule_kind = match platform {
            IdentityPlatform::Linux => "linux_file",
            IdentityPlatform::Darwin => "darwin_signature",
        };
        if !hosts
            .admitted
            .iter()
            .any(|rule| rule_kind_of(rule) == rule_kind)
        {
            return Err(refuse(3, Reason::PlatformUnsupported, None));
        }
        return Err(refuse(3, Reason::HolderUnlisted, classes.first().copied()));
    }
    let Some((host, executable)) = readable.first() else {
        return Err(refuse(3, Reason::HolderUnreadable, None));
    };
    Ok(admit(TerminalHost::Process {
        identity: identity_label(executable),
        pid: host.pid,
        started_at: host.started_at.clone(),
    }))
}

fn rule_kind_of(rule: &IdentityRule) -> &'static str {
    match rule {
        IdentityRule::LinuxFile { .. } => "linux_file",
        IdentityRule::DarwinSignature { .. } => "darwin_signature",
    }
}

#[cfg(target_os = "linux")]
pub mod linux;

#[cfg(test)]
#[path = "terminal_check_tests.rs"]
mod tests;
