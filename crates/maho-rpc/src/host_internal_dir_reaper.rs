//! Opportunistic GC of leftover `senpi-rpc-host-internal-*` directories: in the endpoint daemon directories a
//! caller names (where hops live since senpi#7452), in the tmpdir and in the `/tmp` fallback root (senpi#3487).
//!
//! Safe without any lock: a directory is removed only when it belongs to this user, is older than 60 s, holds
//! nothing but its `.owner` record, is owned by a provably dead process, and no listening socket is still bound
//! inside it. The last check matters when a hop's socket NAME was unlinked while its host keeps serving: the
//! directory then looks empty and ownerless, yet it is the only route to a live host (senpi#7452).
use crate::host_lifecycle::{INTERNAL_HOST_DIR_PREFIX, internal_host_dir_roots};
use std::path::Path;

const MIN_AGE_MS: u64 = 60_000;

/// Reaps every root the internal hop directories may live in, plus the endpoint daemon directories a caller names
/// (`host_dirs`): where hops live since senpi#7452. The roots are each scanned with the bound socket list, so a hop
/// whose socket name was unlinked while its host still serves is kept (senpi#7452).
pub fn reap_orphaned_internal_host_dirs(host_dirs: &[&Path]) {
    let served = listening_unix_socket_paths();
    let roots = internal_host_dir_roots();
    for root in host_dirs
        .iter()
        .copied()
        .chain(roots.iter().map(std::path::PathBuf::as_path))
    {
        reap_orphaned_internal_host_dirs_in_served(root, now_ms(), &owner_is_gone, &served);
    }
}
/// Linux lists every bound unix socket in `/proc/net/unix` by the path it was bound at, and keeps that path after
/// the name is unlinked. Flag `0x10000` (`__SO_ACCEPTCON`) marks a listener. Elsewhere nothing equivalent is cheap
/// to read, and a served hop there keeps its socket entry.
#[cfg(target_os = "linux")]
pub fn listening_unix_socket_paths() -> Vec<String> {
    match std::fs::read_to_string("/proc/net/unix") {
        Ok(table) => parse_listening_unix_sockets(&table),
        Err(_) => Vec::new(),
    }
}
#[cfg(not(target_os = "linux"))]
pub fn listening_unix_socket_paths() -> Vec<String> {
    Vec::new()
}
/// The bound, listening paths of a `/proc/net/unix` table (senpi `listeningUnixSocketPaths`): a row counts only
/// when its flags carry `__SO_ACCEPTCON`.
pub fn parse_listening_unix_sockets(table: &str) -> Vec<String> {
    table
        .lines()
        .skip(1)
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let _num = fields.next()?;
            let _refcount = fields.next()?;
            let _protocol = fields.next()?;
            let flags = fields.next()?;
            let _type = fields.next()?;
            let _state = fields.next()?;
            let _inode = fields.next()?;
            let accepting = u64::from_str_radix(flags, 16).is_ok_and(|flags| flags & 0x10000 != 0);
            accepting.then(|| fields.collect::<Vec<_>>().join(" "))
        })
        .filter(|path| !path.is_empty())
        .collect()
}
fn now_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64)
}
/// Provably dead: the pid is gone, or runs with another start time. A live pid whose start time cannot be read
/// is assumed alive rather than stealing its lock.
fn owner_is_gone(pid: u32, recorded: &str) -> bool {
    if !crate::host_reservations::process_is_live(pid) {
        return true;
    }
    crate::host_reservations::read_process_start_time(pid)
        .is_some_and(|current| current != recorded)
}
/// One root, with the clock and the liveness proof injected so the decision is deterministic in tests.
pub fn reap_orphaned_internal_host_dirs_in(
    root: &Path,
    now: u64,
    gone: &dyn Fn(u32, &str) -> bool,
) {
    reap_orphaned_internal_host_dirs_in_served(root, now, gone, &[]);
}
/// [`reap_orphaned_internal_host_dirs_in`] also keeping a directory whose socket name is gone but whose listener
/// still serves: a bound path under it (`served`) is evidence nothing else can give once the name is unlinked
/// (senpi#7452).
pub fn reap_orphaned_internal_host_dirs_in_served(
    root: &Path,
    now: u64,
    gone: &dyn Fn(u32, &str) -> bool,
    served: &[String],
) {
    let Ok(entries) = std::fs::read_dir(root) else {
        return;
    };
    for entry in entries.filter_map(Result::ok) {
        if !entry.file_type().is_ok_and(|kind| kind.is_dir())
            || !entry
                .file_name()
                .to_string_lossy()
                .starts_with(INTERNAL_HOST_DIR_PREFIX)
        {
            continue;
        }
        let dir = entry.path();
        let Some(owner) = std::fs::read_to_string(dir.join(".owner"))
            .ok()
            .and_then(|text| serde_json::from_str::<serde_json::Value>(&text).ok())
        else {
            continue;
        };
        let (Some(pid), Some(start), Some(created)) = (
            owner["pid"]
                .as_u64()
                .and_then(|pid| u32::try_from(pid).ok()),
            owner["processStartTime"]
                .as_str()
                .filter(|start| !start.is_empty()),
            owner["createdAt"].as_u64(),
        ) else {
            continue;
        };
        if created >= now.saturating_sub(MIN_AGE_MS) {
            continue;
        }
        let prefix = format!("{}/", dir.display());
        let still_serving = served.iter().any(|path| path.starts_with(&prefix));
        // A hop whose socket NAME was unlinked while its host keeps serving: the directory looks empty and
        // ownerless, yet it is the only route to a live host (senpi#7452).
        if still_serving {
            continue;
        }
        if std::fs::read_dir(&dir).is_ok_and(|inner| inner.count() == 1) && gone(pid, start) {
            let _ = std::fs::remove_dir_all(&dir);
        }
    }
}
#[cfg(test)]
mod tests {
    use super::*;
    /// A temp dir under the short root: socket paths here must fit `sun_path` even when TMPDIR
    /// is the long macOS per-user temp dir.
    fn short_tempdir() -> tempfile::TempDir {
        tempfile::tempdir_in("/tmp").expect("short temp dir")
    }
    fn make(root: &Path, name: &str, created: u64, extra: bool) -> std::path::PathBuf {
        let dir = root.join(format!("{INTERNAL_HOST_DIR_PREFIX}{name}"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join(".owner"),
            serde_json::json!({"pid":7,"processStartTime":"5","createdAt":created}).to_string(),
        )
        .unwrap();
        if extra {
            std::fs::write(dir.join("host.sock"), "").unwrap();
        }
        dir
    }
    #[test]
    fn only_old_owner_only_dirs_of_provably_dead_owners_are_removed() {
        let temp = short_tempdir();
        let now = 1_000_000;
        let old = make(temp.path(), "old", now - 120_000, false);
        let young = make(temp.path(), "young", now - 1_000, false);
        let busy = make(temp.path(), "busy", now - 120_000, true);
        let alive = make(temp.path(), "alive", now - 120_000, false);
        let stranger = temp.path().join("unrelated");
        std::fs::create_dir(&stranger).unwrap();
        std::fs::write(
            alive.join(".owner"),
            serde_json::json!({"pid":8,"processStartTime":"5","createdAt":now-120_000}).to_string(),
        )
        .unwrap();
        reap_orphaned_internal_host_dirs_in(temp.path(), now, &|pid, _| pid == 7);
        assert!(!old.exists());
        assert!(young.exists());
        assert!(busy.exists());
        assert!(alive.exists());
        assert!(stranger.exists());
    }
    #[test]
    fn an_owner_record_without_a_start_time_is_never_reaped() {
        let temp = short_tempdir();
        let dir = temp.path().join(format!("{INTERNAL_HOST_DIR_PREFIX}x"));
        std::fs::create_dir(&dir).unwrap();
        std::fs::write(
            dir.join(".owner"),
            r#"{"pid":7,"processStartTime":"","createdAt":1}"#,
        )
        .unwrap();
        reap_orphaned_internal_host_dirs_in(temp.path(), 10_000_000, &|_, _| true);
        assert!(dir.exists());
    }
    /// issue-7452-rpc-hop-dir-ownership.test.ts "places the hop under the host's own daemon directory, not the
    /// shared temp dir" (a daemon dir too deep for sun_path keeps the temp-dir placement).
    #[test]
    fn the_hop_lives_under_the_daemon_directory_when_it_fits() {
        let temp = short_tempdir();
        let daemon_dir = temp.path().join("agent/rpc-host-daemon/0123456789abcdef");
        let internal =
            crate::host_lifecycle::create_internal_socket_path(&daemon_dir, std::env::consts::OS)
                .expect("internal path");
        let dir = internal.dir.expect("a hop directory");
        assert!(
            dir.parent() == Some(daemon_dir.as_path()),
            "{dir:?} under {daemon_dir:?}"
        );
        assert!(
            dir.file_name()
                .unwrap()
                .to_string_lossy()
                .starts_with(INTERNAL_HOST_DIR_PREFIX)
        );
        let _ = std::fs::remove_dir_all(&dir);
        let deep = temp.path().join("d".repeat(120));
        let fallback = crate::host_lifecycle::create_internal_socket_path(&deep, "linux")
            .expect("falls back to the temp roots");
        let fallback_dir = fallback.dir.expect("a hop directory");
        assert!(!fallback_dir.starts_with(&deep));
        let _ = std::fs::remove_dir_all(&fallback_dir);
    }

    /// issue-7452 "keeps a dead-owner hop whose socket name is gone but whose listener still serves": Linux lists
    /// the bound path in `/proc/net/unix` even after the name is unlinked.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_serving_hop_whose_name_is_gone_is_kept() {
        let temp = short_tempdir();
        let hop = temp.path().join(format!("{INTERNAL_HOST_DIR_PREFIX}7452"));
        std::fs::create_dir(&hop).unwrap();
        let socket_path = hop.join("host.sock");
        let listener = tokio::net::UnixListener::bind(&socket_path).unwrap();
        std::fs::remove_file(&socket_path).unwrap();
        // Written last: until then the directory is never an ownerless, listener-free hop another run's reaper
        // could take.
        std::fs::write(
            hop.join(".owner"),
            serde_json::json!({"pid":2_147_483_000,"processStartTime":"2000-01-01T00:00:00Z","createdAt":now_ms().saturating_sub(120_000)}).to_string(),
        )
        .unwrap();
        // Only this test's own directory is scanned: the real temp roots are never touched.
        reap_orphaned_internal_host_dirs_in_served(
            temp.path(),
            now_ms(),
            &owner_is_gone,
            &listening_unix_socket_paths(),
        );
        assert!(hop.join(".owner").exists(), "the serving hop is kept");
        drop(listener);
        reap_orphaned_internal_host_dirs_in_served(
            temp.path(),
            now_ms(),
            &owner_is_gone,
            &listening_unix_socket_paths(),
        );
        assert!(
            !hop.join(".owner").exists() || !hop.exists(),
            "the unserved hop is reaped"
        );
    }

    /// The `/proc/net/unix` row shape: only `__SO_ACCEPTCON` rows are listeners, and the path keeps a space.
    #[test]
    fn only_accepting_rows_name_a_bound_listener() {
        let table = "Num       RefCount Protocol Flags    Type St Inode Path\n            ffff0001: 00000002 00000000 00010000 0001 01  1234 /tmp/hop/host.sock\n            ffff0002: 00000003 00000000 00000000 0002 03  1235 /tmp/other.sock\n            ffff0003: 00000002 00000000 00010004 0001 01  1236 /tmp/with space.sock\n";
        assert_eq!(
            parse_listening_unix_sockets(table),
            ["/tmp/hop/host.sock", "/tmp/with space.sock"]
        );
    }

    #[cfg(unix)]
    #[test]
    fn the_real_liveness_proof_keeps_this_process_and_releases_a_dead_pid() {
        let own = std::process::id();
        let start = crate::host_reservations::read_process_start_time(own).unwrap_or_default();
        assert!(!owner_is_gone(own, &start));
        assert!(
            owner_is_gone(own, "not-the-start-time")
                || crate::host_reservations::read_process_start_time(own).is_none()
        );
        assert!(owner_is_gone(u32::MAX, "1"));
    }
}
