//! Windows network paths that can reach this computer's own disks past the guard (senpi `network-paths.ts`,
//! senpi#9445). Judged only while this computer has a folder the desktop moved.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr, SocketAddrV6, ToSocketAddrs, UdpSocket};
use std::path::Path;
use std::time::Duration;

use crate::walk::Walk;

/// One limit for all name lookups of a call: Windows needs up to 3 s to say that a name is unknown.
const NAMES_DEADLINE: Duration = Duration::from_millis(5000);

/// Socket addresses, since a link-local IPv6 address means nothing without its zone.
pub(crate) type HostResolver = fn(&str) -> io::Result<Vec<SocketAddr>>;

pub(crate) fn resolve_host(host: &str) -> io::Result<Vec<SocketAddr>> {
    Ok((host, 0).to_socket_addrs()?.collect())
}

pub(crate) struct PathProblem {
    pub(crate) path: String,
    pub(crate) why: String,
}

fn separator(letter: char) -> bool {
    letter == '/' || letter == '\\'
}

/// The server of an ordinary share, or what is wrong with the path without asking who the server is.
fn server_of(path: &str) -> Option<Result<String, String>> {
    let rest = path.strip_prefix(separator)?.strip_prefix(separator)?;
    let lower = rest.to_ascii_lowercase().replace('\\', "/");
    // SAFETY-DIVERGENCE(senpi moved-path-guard/network-paths.ts): knows `\\.\` and `\\?\UNC\` only; mhc takes
    // every `\\?\` path for a device path but a plain drive, so `GLOBALROOT` and volume names too.
    let drive = matches!(
        lower.as_bytes(),
        [b'?', b'/', letter, b':', b'/', ..] if letter.is_ascii_alphabetic()
    );
    if lower.starts_with("./") || (lower.starts_with("?/") && !drive) {
        return Some(Err(format!("{path} is a device path")));
    }
    let end = rest.find(|letter: char| separator(letter) || letter == '?')?;
    let (server, tail) = rest.split_at(end);
    let share = tail
        .strip_prefix(separator)?
        .trim_start_matches(separator)
        .split(separator)
        .next()?;
    if server.is_empty() || share.is_empty() {
        return None;
    }
    if share.ends_with('$') {
        return Some(Err(format!(
            "{share} on {server} is an administrative share"
        )));
    }
    // WebDAV spells the port and TLS into the host: `server@SSL@8443`.
    let host = server.split('@').next().unwrap_or(server);
    Some(Ok(host.to_lowercase()))
}

/// The addresses of a host that needs no lookup: a literal one, or a name of this computer.
pub(crate) fn without_lookup(host: &str) -> Option<Vec<SocketAddr>> {
    let own_name = std::env::var("COMPUTERNAME").is_ok_and(|name| name.eq_ignore_ascii_case(host));
    if host == "localhost" || own_name {
        return Some(vec![SocketAddr::from(([127, 0, 0, 1], 0))]);
    }
    if let Some(name) = host.strip_suffix(".ipv6-literal.net") {
        let (address, zone) = name.split_once('s').unwrap_or((name, "0"));
        let address = address.replace('-', ":").parse().ok()?;
        let zone = zone.parse().ok()?;
        return Some(vec![SocketAddr::V6(SocketAddrV6::new(address, 0, 0, zone))]);
    }
    let address: IpAddr = host.parse().ok()?;
    Some(vec![SocketAddr::new(address, 0)])
}

/// Only an address of this computer can be bound to. Any answer but "not available" leaves the question open.
pub(crate) fn bound_here(bound: io::Result<()>) -> io::Result<bool> {
    match bound {
        Ok(()) => Ok(true),
        Err(error) if error.kind() == io::ErrorKind::AddrNotAvailable => Ok(false),
        Err(error) => Err(error),
    }
}

// SAFETY-DIVERGENCE(senpi moved-path-guard/network-paths.ts): compares with the list of the network
// interfaces; mhc binds the address and refuses the path when that gives no answer.
fn is_this_machine(mut address: SocketAddr) -> io::Result<bool> {
    address.set_ip(address.ip().to_canonical());
    address.set_port(0);
    if address.ip().is_loopback() || address.ip().is_unspecified() {
        return Ok(true);
    }
    bound_here(UdpSocket::bind(address).map(drop))
}

/// Whether any of `addresses` is this computer's, and else whether all of them are known not to be.
fn any_is_this_machine(addresses: &[SocketAddr]) -> io::Result<bool> {
    let mut open = None;
    for address in addresses {
        match is_this_machine(*address) {
            Ok(true) => return Ok(true),
            Ok(false) => {}
            Err(error) => open = Some(error),
        }
    }
    open.map_or(Ok(false), Err)
}

/// `WSAHOST_NOT_FOUND` and `WSANO_DATA`: the only answers that let a host without addresses pass.
fn does_not_exist(error: &io::Error) -> bool {
    matches!(error.raw_os_error(), Some(11001 | 11004))
}

/// The first of `servers` that must not be used.
async fn server_problem(
    resolver: HostResolver,
    servers: Vec<(String, Result<String, String>)>,
) -> Option<PathProblem> {
    let deadline = tokio::time::Instant::now() + NAMES_DEADLINE;
    let mut hosts = HashMap::new();
    for (path, server) in &servers {
        match server {
            Err(why) => {
                return Some(PathProblem {
                    path: path.clone(),
                    why: why.clone(),
                });
            }
            Ok(host) => {
                hosts.entry(host.clone()).or_insert_with(|| path.clone());
            }
        }
    }
    let mut pending = Vec::new();
    for (host, path) in hosts {
        let (send, receive) = tokio::sync::oneshot::channel();
        let known = without_lookup(&host);
        let name = host.clone();
        let spawned = std::thread::Builder::new()
            .name("moved-path-host".to_owned())
            .spawn(move || {
                let answer = known.map_or_else(|| resolver(&name), Ok);
                // The receiver is gone when the call already gave up on this name.
                drop(send.send(answer));
            });
        if let Err(error) = spawned {
            let why = format!("looking up the server {host} failed: {error}");
            return Some(PathProblem { path, why });
        }
        pending.push((host, path, receive));
    }
    for (host, path, receive) in pending {
        let why = match tokio::time::timeout_at(deadline, receive).await {
            Ok(Ok(Ok(addresses))) => match any_is_this_machine(&addresses) {
                Ok(true) => format!("the server {host} is this computer; use the plain local path"),
                Ok(false) => continue,
                Err(error) => {
                    format!("telling whether the server {host} is this computer failed: {error}")
                }
            },
            Ok(Ok(Err(error))) if does_not_exist(&error) => continue,
            Ok(Ok(Err(error))) => format!("looking up the server {host} failed: {error}"),
            Ok(Err(_)) | Err(_) => format!(
                "the name of the server {host} did not resolve within {} seconds",
                NAMES_DEADLINE.as_secs()
            ),
        };
        return Some(PathProblem { path, why });
    }
    None
}

/// Why one of `paths` must not be used, or `None`. Without a moved folder there is nothing to protect, and no
/// command is refused or waits for a name lookup; when that question has no answer the path is refused.
pub(crate) async fn network_path_problem(walk: &Walk<'_>, paths: &[&Path]) -> Option<PathProblem> {
    if !walk.windows {
        return None;
    }
    let servers = paths
        .iter()
        .filter_map(|path| {
            let path = path.to_string_lossy();
            server_of(&path).map(|server| (path.into_owned(), server))
        })
        .collect::<Vec<_>>();
    let first = servers.first()?.0.clone();
    match walk.has_moved_folder().await {
        Ok(true) => server_problem(walk.hosts, servers).await,
        Ok(false) => None,
        Err(error) => Some(PathProblem {
            path: first,
            why: error.message,
        }),
    }
}
