//! Windows tree-kill planning by creation-checked PIDs (upstream `windows-taskkill-args.ts`).
//!
//! Windows never rewrites `ParentProcessId`, so a bare `taskkill /T` also ends an older
//! unrelated process naming a recycled parent PID (#11006). The tree is read once and only
//! descendants created after their parent are signalled, by explicit `/PID`. Empty means
//! nothing may be signalled (the PID is gone, protected, or an ancestor of this process).
//! The listing runs in a spawned PowerShell child drained on its own thread; the caller still
//! blocks up to [`LISTING_TIMEOUT`] waiting for it. Callers on a hook-timeout path must offload
//! the call to their own worker if that bound matters.

use std::collections::{BTreeMap, BTreeSet};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

const PROTECTED_IMAGES: &[&str] = &[
    "system",
    "smss.exe",
    "csrss.exe",
    "wininit.exe",
    "winlogon.exe",
    "services.exe",
    "lsass.exe",
    "lsaiso.exe",
    "svchost.exe",
];

// Stock powershell.exe 5.1 writes redirected output as UTF-16LE; force UTF-8 so the ASCII
// numeric rows parse instead of decoding to zero rows.
// UTF8Encoding($false) emits no BOM: a BOM would corrupt the first row's PID token and the row
// would be silently dropped by parse_rows.
const LISTING_SCRIPT: &str = "[Console]::OutputEncoding=New-Object System.Text.UTF8Encoding($false); Get-CimInstance Win32_Process | Where-Object { $_.ProcessId -ne $PID } | ForEach-Object { $created = if ($_.CreationDate) { $_.CreationDate.ToFileTimeUtc() } else { 0 }; \"{0} {1} {2} {3}\" -f $_.ProcessId, $_.ParentProcessId, $created, $_.Name }";

const LISTING_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone, PartialEq, Eq)]
struct ProcessRow {
    pid: u32,
    parent_pid: u32,
    created_at: u64,
    name: String,
}

/// Injectable process-table seam; production spawns PowerShell. Tests drive rows/failure.
pub trait WindowsProcessTable {
    fn list(&self) -> Result<String, String>;
}

struct PowerShellTable;

impl WindowsProcessTable for PowerShellTable {
    fn list(&self) -> Result<String, String> {
        let mut child = Command::new("powershell.exe")
            .args(["-NoProfile", "-NonInteractive", "-Command", LISTING_SCRIPT])
            .stdin(Stdio::null())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .map_err(|error| error.to_string())?;
        // Drain stdout on its own thread while the child runs: a listing larger than the pipe
        // buffer would otherwise block the child on write and never reach try_wait.
        let mut pipe = child.stdout.take().expect("piped stdout");
        let reader = std::thread::spawn(move || {
            use std::io::Read;
            let mut stdout = String::new();
            let read = pipe.read_to_string(&mut stdout);
            (read, stdout)
        });
        let deadline = Instant::now() + LISTING_TIMEOUT;
        let status = loop {
            match child.try_wait() {
                Ok(Some(status)) => break status,
                Ok(None) => {
                    if Instant::now() >= deadline {
                        if let Err(error) = child.kill() {
                            return Err(format!("process listing kill failed: {error}"));
                        }
                        if let Err(error) = child.wait() {
                            return Err(format!("process listing reap failed: {error}"));
                        }
                        let _ = reader.join();
                        return Err("process listing timed out".to_string());
                    }
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(error) => {
                    let _ = child.kill();
                    let _ = reader.join();
                    return Err(error.to_string());
                }
            }
        };
        let (read, stdout) = reader.join().unwrap_or_else(|_| {
            (
                Err(std::io::Error::other("listing reader panicked")),
                String::new(),
            )
        });
        read.map_err(|error| format!("process listing read failed: {error}"))?;
        // Only a successful listing is trusted: a failed PowerShell run yields no rows to plan on.
        if !status.success() {
            return Err(format!(
                "process listing failed with status {}",
                status
                    .code()
                    .map_or_else(|| "?".to_owned(), |code| code.to_string())
            ));
        }
        Ok(stdout)
    }
}

/// Plans the taskkill arguments that end `root_pid` and its creation-time-checked
/// descendants by explicit `/PID`. `force` adds `/F`; without it taskkill asks each
/// process to close instead. A failed listing yields no `/T` fallback: callers that cannot
/// establish descendant ownership without the process table must signal nothing.
pub fn windows_taskkill_args(root_pid: u32, force: bool) -> Result<Vec<String>, String> {
    windows_taskkill_args_with(root_pid, force, &PowerShellTable, std::process::id(), None)
}

pub fn windows_taskkill_args_with(
    root_pid: u32,
    force: bool,
    table: &dyn WindowsProcessTable,
    self_pid: u32,
    root_started_at: Option<u64>,
) -> Result<Vec<String>, String> {
    if root_pid == 0 || root_pid == self_pid {
        return Ok(Vec::new());
    }
    let stdout = table.list()?;
    Ok(plan_tree_kill_args(
        root_pid,
        &parse_rows(&stdout),
        self_pid,
        root_started_at,
        force,
    ))
}

fn parse_rows(stdout: &str) -> Vec<ProcessRow> {
    // Defense in depth: strip a leading BOM if the encoder ever emits one.
    let stdout = stdout.strip_prefix('\u{feff}').unwrap_or(stdout);
    stdout
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace();
            let pid: u32 = fields.next()?.parse().ok()?;
            let parent_pid: u32 = fields.next()?.parse().ok()?;
            let created_raw = fields.next()?;
            if created_raw.is_empty() || !created_raw.bytes().all(|byte| byte.is_ascii_digit()) {
                return None;
            }
            let created_at: u64 = created_raw.parse().ok()?;
            let name = fields.collect::<Vec<_>>().join(" ");
            Some(ProcessRow {
                pid,
                parent_pid,
                created_at,
                name,
            })
        })
        .collect()
}

fn plan_tree_kill_args(
    root_pid: u32,
    rows: &[ProcessRow],
    self_pid: u32,
    root_started_at: Option<u64>,
    force: bool,
) -> Vec<String> {
    // An empty listing proves nothing about the root (it may be gone, or the listing failed):
    // signal nothing rather than force-killing a possibly recycled PID unchecked.
    if rows.is_empty() {
        return Vec::new();
    }
    let by_pid: BTreeMap<u32, &ProcessRow> = rows.iter().map(|row| (row.pid, row)).collect();
    let root_exists = by_pid.contains_key(&root_pid);
    if !root_exists && root_started_at.is_none_or(|started| started == 0) {
        return Vec::new();
    }
    let mut tree: BTreeSet<u32> = BTreeSet::from([root_pid]);
    let mut grew = true;
    while grew {
        grew = false;
        for row in rows {
            if tree.contains(&row.pid) || !tree.contains(&row.parent_pid) {
                continue;
            }
            let parent_created = by_pid
                .get(&row.parent_pid)
                .map(|parent| parent.created_at)
                .or(if row.parent_pid == root_pid {
                    root_started_at
                } else {
                    None
                });
            let Some(parent_created) = parent_created else {
                continue;
            };
            if parent_created == 0 || row.created_at == 0 || row.created_at < parent_created {
                continue;
            }
            tree.insert(row.pid);
            grew = true;
        }
    }
    let mut ancestors: BTreeSet<u32> = BTreeSet::from([self_pid]);
    let mut current = by_pid.get(&self_pid).copied();
    while let Some(row) = current {
        let Some(parent) = by_pid.get(&row.parent_pid) else {
            break;
        };
        if ancestors.contains(&parent.pid) || parent.created_at > row.created_at {
            break;
        }
        ancestors.insert(parent.pid);
        current = Some(parent);
    }
    let refused: Vec<u32> = tree
        .iter()
        .copied()
        .filter(|pid| {
            ancestors.contains(pid)
                || by_pid
                    .get(pid)
                    .is_some_and(|row| PROTECTED_IMAGES.contains(&row.name.to_lowercase().as_str()))
        })
        .collect();
    // Upstream contract (windows-process-tree.mjs, 3c7923ff35): pids follow Set insertion order —
    // the root first, then descendants in the order the tree grew. A BTreeSet here sorted by PID
    // value put a small descendant PID (5001) before the root (2147480001); emit root-first instead.
    // Upstream windows-process-tree.mjs (3c7923ff35): when anything in the tree is refused
    // (protected image or self-ancestor) but the root itself is not, only the root is
    // signalled — grandchildren of a refused member cannot be proven safe to reach. When
    // the root itself is refused, nothing is signalled. The missing root is then filtered
    // out as a kill target (its PID may already be recycled).
    let mut pids: Vec<u32> = if refused.is_empty() {
        let mut ordered = vec![root_pid];
        ordered.extend(tree.iter().copied().filter(|pid| *pid != root_pid));
        ordered
    } else if refused.contains(&root_pid) {
        Vec::new()
    } else {
        vec![root_pid]
    };
    if !root_exists {
        pids.retain(|pid| *pid != root_pid);
    }
    if pids.is_empty() {
        return Vec::new();
    }
    let mut args = Vec::new();
    if force {
        args.push("/F".to_string());
    }
    for pid in pids {
        args.push("/PID".to_string());
        args.push(pid.to_string());
    }
    args
}

#[cfg(test)]
mod tests {
    use super::*;

    struct Rows(&'static str);
    impl WindowsProcessTable for Rows {
        fn list(&self) -> Result<String, String> {
            Ok(self.0.to_string())
        }
    }
    struct Failing;
    impl WindowsProcessTable for Failing {
        fn list(&self) -> Result<String, String> {
            Err("listing unavailable".to_string())
        }
    }

    const ROOT: u32 = 2_147_480_001;
    const PROCESS_ROWS: &str = "2147480001 4 200 node.exe\r\n5001 2147480001 300 bash.exe\r\n5002 2147480001 100 older-unrelated.exe";

    #[test]
    fn only_creation_checked_descendants_are_signalled() {
        let args =
            windows_taskkill_args_with(ROOT, false, &Rows(PROCESS_ROWS), 9999, None).unwrap();
        assert_eq!(args, vec!["/PID", &ROOT.to_string(), "/PID", "5001"]);
        let forced =
            windows_taskkill_args_with(ROOT, true, &Rows(PROCESS_ROWS), 9999, None).unwrap();
        assert_eq!(
            forced,
            vec!["/F", "/PID", &ROOT.to_string(), "/PID", "5001"]
        );
    }

    #[test]
    fn empty_listing_signals_nothing_for_either_pass() {
        assert!(
            windows_taskkill_args_with(ROOT, false, &Rows(""), 9999, None)
                .unwrap()
                .is_empty()
        );
        assert!(
            windows_taskkill_args_with(ROOT, true, &Rows(""), 9999, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn failed_listing_signals_nothing_for_either_pass() {
        assert!(windows_taskkill_args_with(ROOT, false, &Failing, 9999, None).is_err());
        assert!(windows_taskkill_args_with(ROOT, true, &Failing, 9999, None).is_err());
    }

    #[test]
    fn self_and_zero_pids_plan_nothing_without_listing() {
        assert!(
            windows_taskkill_args_with(0, true, &Failing, 9999, None)
                .unwrap()
                .is_empty()
        );
        assert!(
            windows_taskkill_args_with(9999, true, &Failing, 9999, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn refused_descendant_limits_signalling_to_the_root() {
        // Upstream contract (windows-process-tree.mjs): any refusal in the tree with an
        // unrefused root signals only the root — descendants past a protected member
        // cannot be proven safe to reach, so 5003 is not signalled alongside the root.
        let rows = "100 4 200 node.exe\r\n5001 100 300 services.exe\r\n5003 100 400 bash.exe";
        let args = windows_taskkill_args_with(100, false, &Rows(rows), 9999, None).unwrap();
        assert_eq!(args, vec!["/PID", "100"]);
        let forced = windows_taskkill_args_with(100, true, &Rows(rows), 9999, None).unwrap();
        assert_eq!(forced, vec!["/F", "/PID", "100"]);
    }

    #[test]
    fn refused_root_signals_nothing() {
        // The root itself is protected: nothing in the tree may be signalled.
        let rows = "100 4 200 services.exe\r\n5003 100 400 bash.exe";
        assert!(
            windows_taskkill_args_with(100, true, &Rows(rows), 9999, None)
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn missing_root_still_signals_verified_descendants_root_first_excluded() {
        // Root 100 is gone from the listing but its spawn-time bound is known: the verified
        // descendant 5003 is signalled and the missing root itself is never a kill target.
        let rows = "5003 100 400 bash.exe";
        let args = windows_taskkill_args_with(100, true, &Rows(rows), 9999, Some(50)).unwrap();
        assert_eq!(args, vec!["/F", "/PID", "5003"]);
    }

    #[test]
    fn self_ancestor_chain_reaching_the_root_refuses_everything() {
        // Upstream windows-process-tree.mjs (3c7923ff35) walks the ancestors set from self
        // (9999) up through 5003 to the root 100 itself, so the root is refused and
        // `refused.includes(rootPid) ? []` signals nothing. A self-ancestor inside the tree
        // always pulls the root in too (tree and ancestor walks share the created_at order),
        // so the root-only path is reached through a protected descendant instead — see
        // refused_descendant_limits_signalling_to_the_root.
        let rows = "100 4 200 node.exe\r\n5003 100 300 bash.exe\r\n9999 5003 400 node.exe";
        let args = windows_taskkill_args_with(100, false, &Rows(rows), 9999, None).unwrap();
        assert!(
            args.is_empty(),
            "root in the self-ancestor chain must refuse the tree: {args:?}"
        );
        let forced = windows_taskkill_args_with(100, true, &Rows(rows), 9999, None).unwrap();
        assert!(forced.is_empty());
    }
}

#[cfg(test)]
#[cfg(test)]
mod refusal_tests {
    use super::*;

    // Rows: pid parent created name. ROOT=1000, child 1001 (created 300 > parent 200),
    // grandchild 1002 (400), protected child 1003 (svchost.exe), ancestor 900 (self 9999
    // created 500; its parent 900 created 100 < 500, so 900 is self's ancestor).
    const ROWS: &str = "1000 4 200 node.exe\r\n1001 1000 300 bash.exe\r\n1002 1001 400 git.exe\r\n1003 1000 350 svchost.exe\r\n900 4 100 sched.exe\r\n9999 900 500 self.exe";

    fn plan(rows: &str, root: u32, started: Option<u64>) -> Vec<String> {
        plan_tree_kill_args(root, &parse_rows(rows), 9999, started, false)
    }

    #[test]
    fn root_first_then_descendants_in_tree_order() {
        let clean = "1000 4 200 node.exe\r\n1001 1000 300 bash.exe\r\n1002 1001 400 git.exe";
        assert_eq!(
            plan(clean, 1000, None),
            vec!["/PID", "1000", "/PID", "1001", "/PID", "1002"]
        );
    }

    #[test]
    fn a_protected_descendant_refuses_the_whole_tree() {
        // Upstream contract (windows-process-tree.mjs): ANY refused node (here protected
        // svchost.exe 1003) with a clean root signals ONLY the root, never the clean
        // descendants. The protected descendant itself is never signalled.
        assert_eq!(plan(ROWS, 1000, None), vec!["/PID", "1000"]);
    }

    #[test]
    fn a_protected_root_signals_nothing() {
        assert!(plan(ROWS, 1003, None).is_empty());
    }

    #[test]
    fn an_ancestor_root_signals_nothing() {
        // self(9999) -> 900: the ancestor set contains 900, so signalling it is refused entirely.
        assert!(plan(ROWS, 900, None).is_empty());
    }

    #[test]
    fn a_refused_non_root_node_signals_only_the_root() {
        // Protected child under an otherwise clean root: refused is non-root, so only root.
        let rows = "1000 4 200 node.exe\r\n1003 1000 350 svchost.exe";
        assert_eq!(plan(rows, 1000, None), vec!["/PID", "1000"]);
    }

    #[test]
    fn a_missing_root_with_started_at_signals_only_creation_checked_descendants() {
        let rows = "1001 1000 300 bash.exe\r\n1002 1000 100 older.exe";
        // Root absent but started at 200: the 300 descendant qualifies, the 100 one does not,
        // and the missing root itself is never a kill target.
        assert_eq!(plan(rows, 1000, Some(200)), vec!["/PID", "1001"]);
        // Without a proven root start, nothing is signalled.
        assert!(plan(rows, 1000, None).is_empty());
        assert!(plan(rows, 1000, Some(0)).is_empty());
    }

    #[test]
    fn force_true_prepends_slash_f() {
        let rows = &parse_rows(ROWS);
        let forced = plan_tree_kill_args(1003, rows, 9999, None, true);
        assert!(
            forced.is_empty(),
            "protected root stays empty even forced: {forced:?}"
        );
        let clean = "1000 4 200 node.exe\r\n1001 1000 300 bash.exe";
        let forced = plan_tree_kill_args(1000, &parse_rows(clean), 9999, None, true);
        assert_eq!(forced, vec!["/F", "/PID", "1000", "/PID", "1001"]);
        let unforced = plan_tree_kill_args(1000, &parse_rows(clean), 9999, None, false);
        assert_eq!(unforced, vec!["/PID", "1000", "/PID", "1001"]);
    }

    #[test]
    fn stale_descendants_are_never_included() {
        let rows = "1000 4 200 node.exe\r\n1001 1000 150 older.exe\r\n1002 1000 300 newer.exe";
        assert_eq!(plan(rows, 1000, None), vec!["/PID", "1000", "/PID", "1002"]);
    }

    #[cfg(windows)]
    #[test]
    fn powershell_table_lists_real_rows() {
        let rows = PowerShellTable
            .list()
            .expect("real listing succeeds on Windows");
        assert!(
            !rows.starts_with('\u{feff}'),
            "listing must not start with a BOM (first row PID would be dropped)"
        );
        let parsed = parse_rows(&rows);
        assert!(!parsed.is_empty(), "real listing must yield rows");
        assert!(
            parsed
                .iter()
                .all(|row| row.pid > 0 || row.name == "System Idle Process"),
            "every parsed row must carry a pid: {parsed:?}"
        );
    }
}
