fleet 708ce696 finished on linux5 (linux5.node.k8s.sparrow.local).

park-base port | Port the predecessor the three #16856 fixes need. It is the upstream state at merge 2245ded2624 (the 89b9f1a830 park flag and EOF grace, plus park-descendants and the native-process helpers). The fork has no `TerminateOptions.park`, no EOF park path and no descendant ownership proof. | files: crates/omo/senpi-task/src/runners/types.rs, crates/omo/senpi-task/src/runners/rpc/process.rs, crates/omo/senpi-task/src/runners/rpc/terminate.rs, crates/omo/senpi-task/src/runners/rpc/park_descendants.rs (new), crates/omo/senpi-task/src/runners/rpc/mod.rs, crates/omo/senpi-task/src/platform/native_process.rs, crates/omo/senpi-task/src/platform/mod.rs, crates/omo/senpi-task/src/manager/child_handle.rs, crates/omo/senpi-task/src/runners/rpc/handle.rs, crates/omo/senpi-task/src/lifecycle/port.rs, crates/omo/senpi-task/src/lifecycle/shutdown.rs, crates/omo/components/maho-omo-task/src/residency_registry.rs, + test/literal sites (listed below)

Ask: Investigate park-base for #16856 and write an exact predecessor port plan. — wanted: a plan another worker can apply as-is. For you: the investigation is done, the plan is below, and no files were changed. Now: no task remains. Next: no task remains.

## Verdict
**port.** I checked fork origin/main `fa485c1076a`.
- `TerminateOptions` has only `sigkill_delay_ms` (types.rs:86-89).
- terminate.rs has no park/EOF path. Its Windows path sits in a `#[cfg(not(unix))]` private module and ignores options.
- There is no park_descendants module, no `observe_windows_exit` and no `end_windows_descendant`.
- `suspend_handle_owned` calls `handle.terminate()` with no options (shutdown.rs:186-188).

**Upstream history.**
- `/tmp/omo-plan-mirrors/omo.git` is broken (no HEAD). I read upstream through the `/tmp/cmpwt-omo-06` worktree, read-only.
- `git log -S'park' b7c46d9dd8 -- packages/senpi-task/src/runners/rpc` lists only the three rows, plus unrelated "pending-work park" commits (57ae68d9d6f, b28eb3d05b3, c68b5beed53).
- The order is: `89b9f1a830` (03:10) → **`2245ded2624`** (merge "preserve owned descendants through cooperative RPC park", not a campaign row) → `a2ee01cd20` → `b7c46d9dd8`.
- So `b7c46d9dd8^` = a2ee01cd20. The pre-feature state is `89b9f1a830^`, which has no `park` anywhere. That state matches the fork's terminate.rs.
- **park-base target state = upstream 2245ded2624** for terminate.ts, park-descendants.ts, native-process.ts and types.ts, plus 89b9f1a830's plumbing (port.ts, child-handle.ts, shutdown.ts, residency-registry.ts).

## Upstream behavior (state 2245ded2624)
- **`TerminateOptions.park?: boolean`** (runners/types.ts): "A parked child hands its session to another process. Give it a chance to finish its last write."
- **Plumbing:**
  - `ResidentHandle.terminate(options?)` (lifecycle/port.ts).
  - `ManagedChildHandle.terminate?(options?)`, and `adaptRpcHandle` forwards options (manager/child-handle.ts).
  - residency-registry `toResidentHandle` forwards options.
  - Only `suspendHandle` passes `{ park: true }` (shutdown.ts:123).
  - `reconcile-reclamation.ts:255,307` and `reconcile.ts:333,364` call `handle.terminate?.()` **without** options. Destroy also calls without options.
- **`terminateRpcChild`:**
  - If pid is undefined, it returns.
  - On win32 it calls `terminateWindowsProcessTree(child, options)`.
  - POSIX is unchanged and ignores `park`.
- **`terminateWindowsProcessTree(child, options?)`**, exported so tests can call it on any OS:
  1. If pid is undefined or the child has exited, return. Set `observationMs = 2000`.
  2. If `options.park` and stdin is writable (not destroyed or ended):
     - Run `tree = captureParkTree(pid)`. Then, in a try/finally that calls `tree?.close()`:
     - `grace = observationMs/2`.
     - Only if `tree && finishInput(stdin)` (stdin.end(); false if it throws): `observationMs -= grace`, then wait up to `grace` for the exit.
     - If the child has exited: when `tree` is set, `await reapParkedDescendants(tree.survivors())`; then **return** without taskkill.
  3. Otherwise run the old taskkill flow, but the race window is `observationMs` (whatever is left of the budget). Then SIGKILL, then a bounded wait of 2000.
- **`reapParkedDescendants(owned)`:**
  - For each `[pid, born]`: on win32 call `endWindowsDescendant(pid, born)`. Elsewhere, if `readProcessStartTime(pid) === born`, SIGKILL it and ignore ESRCH.
  - If the list is empty, return.
  - Poll `alive = some(start(pid) === born)` for up to 2000 ms.
  - If any are still alive, throw `Error("An owned RPC descendant survived cooperative exit")`.
- **`parkDescendants(root, born, parents, start, confirm, exited?)`:**
  - BFS from `{root, born}`. For each `[pid, ppid]` of `parents` with `ppid === parent.pid`, skip it when any of these holds:
    - `pid === root`, `pid === process.pid`, `pid <= 0`, or already a candidate;
    - `stamp = start(pid)` is null, or `stamp < parent.stamp`;
    - `parent.pid === root && exited !== undefined && stamp > exited`.
  - Kept pids go into insertion-ordered `candidates` and are queued.
  - If there are no candidates, return empty **without calling confirm**.
  - `current = confirm()`; if it is null, return empty.
  - For candidates in insertion order: `parent = parents.get(pid)` (first snapshot). Accept only if `(parent === root || descendants.has(parent))`, `current.get(pid) === parent` and `start(pid) === stamp`.
- **`captureParkTree(pid)`:**
  1. `born = start(pid)`, or return undefined.
  2. `before = readParentPids()`, and require `before.get(pid) === process.pid`.
  3. `owned = parkDescendants(pid, born, before, start, readParentPids)`.
  4. Re-check `start(pid) === born`.
  5. On win32, `root = observeWindowsExit(pid, born)`.
  6. Return `{ close: () => root?.close(), survivors }`. `survivors()`:
     - `exited = root?.afterExit()`. This is falsy when 0n.
     - If truthy and `after = readParentPids()` exists and lacks `pid`, merge `parkDescendants(pid, born, after, …, exited)` into `owned` (new pids only).
     - Return `[...owned].reverse()`.
- **native-process:**
  - `observeWindowsExit(pid, expected)`: OpenProcess(QUERY_LIMITED). If `GetProcessTimes` fails or creation ≠ expected, close and return undefined. Otherwise return `{ afterExit: () => exit FILETIME or undefined, close }`.
  - `endWindowsDescendant(pid, expected)`: only on win32, and only for pid > 0 that is not our own pid. OpenProcess(QUERY_LIMITED | TERMINATE=0x0001). If the creation time equals expected, `TerminateProcess(h, 1)`. Always close the handle.

## Upstream tests
- **`park-descendants.test.ts`** (merge, 3 tests):
  1. Later-root-generation child is not claimed. With root = pid+100, parents {r+1→r, r+2→r, r+3→r+2}, start = r+1→3 else 7, born 1, exited 5, the result is `[[r+1,3]]`.
  2. A reused parent pid leaves stale and unreadable branches untouched. With born 10 and stamps child 10, c+1 11, c+2 9, c+3 12, c+5 13 (c+4 unreadable), plus `[process.pid, root]`, the result is `[[c,10],[c+1,11]]`.
  3. A changed edge or stamp between samples selects nothing. `before` is {r+1→r, r+2→r+1, r+3→r}. `confirm` sets replaced=true and returns `after` (r+1→r+4). `start` = (r+3 && replaced ? 7 : 3). The result is `[]`.
- **`terminate.test.ts`** (merge): "EOF-cooperating root parking → its uncooperative descendant is gone".
  - Spawn a sibling in `descendant` mode, then the root `process-tree.mjs park` with piped stdin.
  - Call `stop(child, {park:true})`, where stop = win32 ? terminateRpcChild : terminateWindowsProcessTree.
  - Expect exitCode 0, the descendant stopped, and the sibling still running.
  - Fixture `process-tree.mjs`: the `park` arg makes the root exit(0) on stdin end.
- **89b9f1a830 tests:**
  - `park-release.test.ts`: the `park-owner.mjs` writer holds an `O_EXCL` marker, and on stdin EOF closes it, unlinks it and prints `released`. Expect "held" → stop with park → exitCode 0, the marker is gone, and `released` is printed.
  - `terminate.test.ts`: the TERM-ignoring tree test becomes `test.each([false,true])` with `park` passed (stdin piped when park).

## Fork counterpart (origin/main)
- `runners/types.rs:86-89`: `#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)] pub struct TerminateOptions { pub sigkill_delay_ms: Option<u64> }`.
- `runners/rpc/process.rs:31-38`: `RpcChildProcess { pid, spawn_error, stdin: Mutex<Option<ChildStdin>>, … }`. `write_line` is at :138, `has_exited` :151, `wait_exit` :155, and `wait_exit_timeout(&self, Duration) -> Option<ChildExitStatus>` :167.
- `runners/rpc/terminate.rs`:
  - `pub fn terminate_rpc_child(child: &RpcChildProcess, options: TerminateOptions) -> io::Result<()>` calls `platform::terminate(child, pid, delay)`.
  - Unix module: `signal`, `group_exists`.
  - `#[cfg(not(unix))] mod platform` contains the taskkill loop. Its constants are `PROCESS_EXIT_OBSERVATION_TIMEOUT = 2_000ms` and `INTERVAL = 10ms`. It does not do the TS `child.kill("SIGKILL")` fallback; that gap predates this work and is out of scope.
- `platform/native_process.rs`:
  - `pub fn read_process_start_time(pid: u32) -> Option<u64>` :319.
  - `pub fn read_parent_pids() -> Option<BTreeMap<u32,u32>>` :346. On Windows it returns None when the map is empty.
  - `mod win32` (:170-296) has private `type Handle = *mut c_void`, `FileTime{low,high}.ticks()`, and an `extern "system"` block (:227-240) with no `TerminateProcess`.
  - `platform/mod.rs:6-9` re-exports.
- `RpcClient::terminate(&self, options: TerminateOptions)` at protocol_client.rs:70 and :393. This already forwards options to `terminate_rpc_child`.
- `RpcChildHandle::terminate_with(&self, options) -> io::Result<()>` at handle.rs:624. `impl ManagedChildHandle for RpcChildHandle::terminate` at handle.rs:877-882 uses `TerminateOptions::default()`.
- `CloudChildHandle` (handle.rs:755) delegates to `inner.terminate()`.
- `ManagedChildHandle::terminate(&self) -> Result<(), HostError> { Ok(()) }` at manager/child_handle.rs:109-111. There are about 30 impls, so a new required method is not acceptable.
- `ResidentHandle::terminate(&self) -> Result<(), HostError>;` (required) at lifecycle/port.rs:55.
  - Impls: maho-omo-task residency_registry.rs:12 (production); `RevivedResident` reconcile_reclamation.rs:511 (production; upstream drops options here, so keep the default); and test fakes.
- `suspend_handle_owned` at shutdown.rs:137-214. The terminate call is at :186-188: `if handle.kind() == ResidentKind::Rpc && !hosted { best_effort(handle.task_id(), "terminate", handle.terminate(), "suspend"); }`.
- Tests:
  - `runners/rpc/rpc_tests/terminate.rs`, registered in `rpc_tests/mod.rs` and included via `#[cfg(test)] mod rpc_tests;` in rpc/mod.rs:21-22.
  - Fixture `rpc_tests/fake_child.rs`: `fake_child_entry` mode switch at :370-379, `run_process_tree(descendant)` :322-353, `fake_command(mode, env, own_group)` :382, `ChildGuard` :416, `wait_for` :430, and `#[cfg(unix)] is_running` :440.

## Gap
1. There is no `park` field and no way to pass options through `ResidentHandle`/`ManagedChildHandle`.
2. `RpcChildProcess` cannot close stdin (Node `stdin.end()`).
3. The Windows tree kill has no EOF grace or shared budget, and it cannot be called on other OSes, but upstream tests call it on POSIX.
4. The descendant ownership proof (`park_descendants`, `capture_park_tree`, reap) is missing.
5. `observe_windows_exit`, `end_windows_descendant` and the `TerminateProcess` FFI are missing.

## Implementation plan
**1. `runners/types.rs:86-89`.** Add the field:
```rust
pub struct TerminateOptions {
    pub sigkill_delay_ms: Option<u64>,
    /// A parked child hands its session to another process: give it a chance to finish its last write.
    pub park: bool,
}
```
Fix every literal that lacks `..`. Add `park: false` or `..TerminateOptions::default()` at:
- `maho-omo-task/examples/native_foreground_drop.rs:98`
- `examples/native_provider_runner.rs:97`
- `examples/rpc_process_proof.rs:18`
- `senpi-task/src/runners/rpc/rpc_tests/fake_child.rs:422`
- `rpc_tests/model_admission.rs:119`
- `rpc_tests/protocol_client.rs:259`
- `rpc_tests/terminate.rs:21`

This list comes from `git grep 'TerminateOptions {'`.

**2. `runners/rpc/process.rs`.** Add two methods to `impl RpcChildProcess`, next to `write_line`:
```rust
/// Node `stdin.writable && !destroyed && !writableEnded`.
pub fn input_open(&self) -> bool { self.stdin.lock().unwrap_or_else(PoisonError::into_inner).is_some() }
/// Node `stdin.end()`: dropping the pipe gives the stdio RPC host EOF. False when already closed.
pub fn finish_input(&self) -> bool { self.stdin.lock().unwrap_or_else(PoisonError::into_inner).take().is_some() }
```
After this, `write_line` returns the existing `BrokenPipe "stdin is closed"`.

**3. `platform/native_process.rs`.**
- In `mod win32`:
  - Make `type Handle` `pub(super)`.
  - Add `fn TerminateProcess(process: Handle, exit_code: u32) -> i32;` to the extern block and `const PROCESS_TERMINATE: u32 = 0x0001;`.
  - Add `pub(super) fn open(pid: u32, access: u32) -> Option<Handle>`, `pub(super) fn creation_and_exit(handle: Handle) -> Option<(u64, u64)>` (GetProcessTimes on the given handle), `pub(super) fn close(handle: Handle)` and `pub(super) fn terminate(handle: Handle, code: u32)`. Each needs a `// SAFETY:` comment in the existing style.
- At module level, compiled on every OS:
```rust
/// `observeWindowsExit`: holds the original process object across EOF.
pub struct WindowsExitObserver { #[cfg(target_os = "windows")] handle: win32::Handle }
impl WindowsExitObserver {
    /// Exit FILETIME of the held process; `None` when unreadable. A running process reads 0.
    pub fn after_exit(&self) -> Option<u64> // non-Windows: None
}
impl Drop for WindowsExitObserver { /* Windows: win32::close(self.handle) */ }
pub fn observe_windows_exit(pid: u32, expected: u64) -> Option<WindowsExitObserver> // non-Windows: None; Windows: open QUERY_LIMITED, creation != expected => close + None
pub fn end_windows_descendant(pid: u32, expected: u64) // no-op unless Windows && pid != 0 && pid != std::process::id(); open QUERY_LIMITED|TERMINATE, creation == expected => TerminateProcess(h,1); always close
```
- Re-export both functions and `WindowsExitObserver` in `platform/mod.rs:6-9`.

**4. New `runners/rpc/park_descendants.rs`.** Register it as `pub mod park_descendants;` in `rpc/mod.rs`, alphabetically after `parent_extensions`.
```rust
use std::collections::BTreeMap;
use crate::platform::native_process::{WindowsExitObserver, observe_windows_exit, read_parent_pids, read_process_start_time};

pub fn park_descendants(
    root: u32, born: u64, parents: &BTreeMap<u32, u32>,
    start: &dyn Fn(u32) -> Option<u64>,
    confirm: &dyn Fn() -> Option<BTreeMap<u32, u32>>,
    exited: Option<u64>,
) -> Vec<(u32, u64)>
```
- Mirror the TS algorithm exactly, using an insertion-ordered `Vec<(u32,u64)>` for candidates and for the result, plus `contains` checks.
- The self pid is `std::process::id()`, and `pid <= 0` becomes `pid == 0`.
- Iterating the BTreeMap in ascending pid order gives the same results as the TS Map on all three upstream cases (traced by hand).
```rust
pub struct ParkTree { pid: u32, born: u64, owned: Vec<(u32, u64)>, root: Option<WindowsExitObserver> }
pub fn capture_park_tree(pid: u32) -> Option<ParkTree>
impl ParkTree { pub fn survivors(&mut self) -> Vec<(u32, u64)> }  // close = Drop of `root`
```
- In `capture_park_tree`, check `before.get(&pid) == Some(&std::process::id())`.
- `root` is `observe_windows_exit(pid, born)`, which is already None off Windows.
- In `survivors`, map the TS falsy `exited` to `self.root.as_ref().and_then(|r| r.after_exit()).filter(|t| *t != 0)`.

**5. `runners/rpc/terminate.rs`.**
- Move `PROCESS_EXIT_OBSERVATION_TIMEOUT` and `_INTERVAL` to module level.
- `terminate_rpc_child`: under `#[cfg(not(unix))]`, `return terminate_windows_process_tree(child, options);`. Under unix, keep `platform::terminate(child, pid, delay)`. Delete the non-unix `platform` module, because its body moves into:
```rust
/// Unlike SIGTERM on POSIX, taskkill /F can interrupt an owner between a transcript append and
/// unlock; EOF lets the stdio RPC host dispose its session before it exits (#16856).
pub fn terminate_windows_process_tree(child: &RpcChildProcess, options: TerminateOptions) -> io::Result<()>
```
  This function is compiled on every OS. Its logic:
  1. If the pid is None or the child has exited, return `Ok`. Set `let mut observation = PROCESS_EXIT_OBSERVATION_TIMEOUT;`.
  2. If `options.park && child.input_open()`, open a block:
     - `let mut tree = capture_park_tree(pid);` and `let grace = observation / 2;`.
     - If `tree.is_some() && child.finish_input()`: `observation -= grace;` then `child.wait_exit_timeout(grace);`.
     - If `child.has_exited()`: when `tree` is set, `reap_parked_descendants(&t.survivors())?`; then `return Ok(())`.
     - The block ends here, so `tree` is dropped before taskkill. This is the TS `finally tree?.close()`.
  3. Run the existing taskkill spawn and loop, but with `deadline = Instant::now() + observation`. Keep the final `child.wait_exit_timeout(PROCESS_EXIT_OBSERVATION_TIMEOUT)`.
- Add:
```rust
fn reap_parked_descendants(owned: &[(u32, u64)]) -> io::Result<()>
```
  - Windows: `end_windows_descendant(pid, born)`.
  - Unix: if `read_process_start_time(pid) == Some(born)`, call a new `platform::kill_pid(pid: u32) -> io::Result<()>` in the unix module. It SIGKILLs and maps ESRCH to Ok, reusing `signal` at terminate.rs:66-73.
  - If `owned` is empty, return Ok. Otherwise poll `alive` every `PROCESS_EXIT_OBSERVATION_INTERVAL` for up to `PROCESS_EXIT_OBSERVATION_TIMEOUT`.
  - If anything is still alive, return `Err(io::Error::other("An owned RPC descendant survived cooperative exit"))`. Use the exact string.
- Do not use `unwrap` anywhere (the crate sets `unwrap_used = "deny"`).

**6. `manager/child_handle.rs:109`.** Add a defaulted method:
```rust
fn terminate_with_options(&self, options: TerminateOptions) -> Result<(), HostError> { let _ = options; self.terminate() }
```
- Import `crate::runners::types::TerminateOptions`.
- Override it only for `impl ManagedChildHandle for RpcChildHandle` (handle.rs:877): `self.terminate_with(options).map_err(|error| HostError { message: error.to_string() })`.
- Have `terminate()` call `self.terminate_with_options(TerminateOptions::default())`.
- Do not use the name `terminate_with`: it would clash with the inherent `RpcChildHandle::terminate_with` (:624).
- `CloudChildHandle` keeps the default. Its remote client ignores options (remote_cloud.rs:724), and the default still sets `closing`.

**7. `lifecycle/port.rs:55`.** Add a defaulted `fn terminate_with_options(&self, options: TerminateOptions) -> Result<(), HostError> { let _ = options; self.terminate() }` to `ResidentHandle`.
- Override it in `maho-omo-task/src/residency_registry.rs:44-54` `ManagedResident`. Move the body into `terminate_with_options`: same InProcess/no-port guards and the same error string `rpc resident {id} has no terminate port`, ending with `self.0.terminate_with_options(options)`.
- `terminate()` then delegates with `TerminateOptions::default()`.
- Import `senpi_task::runners::types::TerminateOptions`.
- Leave `RevivedResident` and the test fakes on the default, which matches the upstream reconcile adapters that drop options.

**8. `lifecycle/shutdown.rs:187`.** Change the call to `handle.terminate_with_options(TerminateOptions { park: true, ..TerminateOptions::default() })`. This is the only park=true caller, as upstream. `destroy.rs:42,165` stays as is.

## Test plan
| Upstream case | Rust target | Notes |
|---|---|---|
| park-descendants × 3 | new `runners/rpc/rpc_tests/park_descendants.rs`, add `mod park_descendants;` to rpc_tests/mod.rs | `given_a_child_of_a_later_root_generation_when_collecting_after_eof_then_the_old_owner_cannot_claim_it`, `given_a_reused_parent_pid_when_selecting_park_survivors_then_stale_and_unreadable_branches_stay_untouched`, `given_a_changed_edge_or_start_stamp_between_samples_when_parking_then_neither_replacement_is_selected`. `root = std::process::id() + 100`. Case 3 uses `Cell<bool>` so both closures stay `Fn`. Pure and cross-platform. |
| EOF-cooperating root, descendant gone, sibling survives | `rpc_tests/terminate.rs`, `#[cfg(unix)]` (`is_running` is unix-only, :440) | In fake_child.rs add mode `"park"`: `run_process_tree` with a flag that, after printing `PID:`, spawns a thread reading stdin to EOF and then calls `exit_now(0)`. The sibling is `spawn_mode("descendant", false)` plus `read_line_ending_with(.., "READY")`; the root is `spawn_mode("park", false)` (upstream is not detached). On unix call `terminate_windows_process_tree(&child, TerminateOptions{park:true, ..})`. Assert `child.wait_exit().code == Some(0)`, `wait_for(2s, !is_running(desc))`, then `is_running(sibling)`. Clean up with `terminate_rpc_child(&sibling, delay(150))` and assert it stopped. The Windows run of this case is not covered (gap stated). |
| park-release (89b9f1a830) | `rpc_tests/terminate.rs`, cross-platform | Fake mode `"park-owner"`: `OpenOptions::new().write(true).create_new(true)` on the marker path from env `FAKE_PARK_MARKER`, print `held`, read stdin to EOF, drop the file, `remove_file`, print `released`, then `exit_now(0)`. The test uses `tempfile::tempdir()` (dev-dep). Take stdout **once** into one `BufReader` (do not reuse `read_line_ending_with`, which consumes it) and search for `held`. Assert the marker exists, call stop with `park:true` (Windows: `terminate_rpc_child`, else `terminate_windows_process_tree`), assert `code == Some(0)`, the marker is gone, and the next match is `released`. |
| tree test.each park=false/true (89b9f1a830) | change `given_a_child_with_a_term_ignoring_descendant…` (terminate.rs:90-119) | Loop `for park in [false, true]` with `TerminateOptions{sigkill_delay_ms: Some(150), park}`. stdin is already piped by `spawn_command`. Add upstream's `assert_eq!(child.wait_exit().signal, Some(libc::SIGKILL))`. |

No fixed sleeps: use the `wait_for` predicate (fake_child.rs:430) and the child exit condvar.

## Overlap and risks
- **89b9f1a830 sibling:** park-base covers all of its production change, because the merge state rewrote the same block, and the table above also takes its two tests. Its row becomes "already-present after park-base". I recommend one PR for park-base and 89b9f1a830.
- **a2ee01cd20 sibling:** edits the same `terminate_windows_process_tree`. It adds the injected `read_parents`/`spawn_taskkill` parameters, changes `tree.is_some() && finish_input()` to `finish_input()`, and adds a `parents` parameter to `capture_park_tree`. Land park-base first.
- **b7c46d9dd8 sibling:** restructures the same function. It adds a shared deadline (2×2000), `force_windows_tree`, reaping on both exit paths, keeping the root handle until the lookup exits, the `remaining_observation(deadline)` parameter for `reap_parked_descendants`, and a `late-park` fixture mode. It also builds on park-base.
- **12cacfca56 / 1ca0ad2bfe:** probably touch `shutdown.rs` `suspend_handle_owned` (unverified).
- **4cccdd2b85 / 14822bf569:** may touch ResidentHandle adapters (unverified).
- **Risks:**
  - Reaping on Linux relies on init or a subreaper collecting the SIGKILLed zombie within 2 s. A zombie's `/proc/<pid>/stat` stays readable, so `alive()` holds until it is reaped.
  - The Windows FFI is all hand-written `extern "system"` (no windows-sys), so it is checked only on the Windows CI shards.
  - Because `WindowsExitObserver` holds a raw pointer, `ParkTree` is `!Send`. That is fine, since it is used inside one synchronous call.
- **Not verified:** compilation (cargo is forbidden), and the Windows behavior.