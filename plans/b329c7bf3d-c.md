fleet c77ef5b9 finished on teamcity (teamcity.node.k8s.sparrow.local).

b329c7bf3d-c port | task.allowedProviders가 켜져 있으면 자식의 spawnedBy를 기록할 수 없는 process·host 실행을 거절한다(선행 작업: 네이티브 엔진이 spawnedBy를 받는다는 증명) | files: crates/omo/senpi-task/src/runners/types.rs, crates/omo/senpi-task/src/runners/rpc/spawn.rs, crates/omo/senpi-task/src/runners/rpc_process.rs, crates/omo/senpi-task/src/runners/rpc_host/session_client_opening.rs, crates/omo/senpi-task/src/child_model_scope.rs, crates/omo/senpi-task/src/provider_request_gate.rs, crates/omo/senpi-task/src/runners/engine_spawned_by.rs, crates/maho-cli/src/main.rs, crates/maho-cli/src/cli/task_host.rs, crates/maho-cli/src/cli/task_runners.rs

Ask: b329c7bf3d-c 이식 계획 조사 - wanted: 다른 워커가 다시 조사하지 않고 적용할 수 있는 정확한 계획. For you: 판정은 port입니다. 다만 그대로 옮기면 회귀가 생깁니다. 포크의 네이티브 엔진은 지금 spawnedBy를 받는다고 증명되지 않아서, allowlist를 켜는 순간 모든 위임이 거절될 수 있습니다. 그래서 0단계 선행 작업을 함께 넣었습니다. 모든 조사는 git show/grep으로 읽기만 했고 빌드는 하지 않았습니다. 지정된 미러 `/tmp/omo-plan-mirrors/omo.git`은 HEAD·config가 없는 깨진 저장소였습니다. 같은 커밋이 있는 `/tmp/cmp1220/omo.git`을 대신 읽었습니다. Now: 남은 작업 없음. Next: 남은 작업 없음.

## Verdict
**port.** 포크에는 `spawnedBy`를 빠뜨리는 실행을 경고만 하고 그대로 진행하는 코드가 있습니다(spawn.rs:416-439, session_client_opening.rs:41-46). allowlist가 켜졌을 때 거절하는 코드는 없습니다. `requireAncestry`, `ancestryUnrecordedRefusal`, `DelegationRefusedAncestryUnrecorded`, `requireSpawnedBy`에 해당하는 것은 포크에서 검색되지 않았습니다.

## Upstream behavior (b329c7bf3d, 담당 범위)
- `RpcRunnerSpec.requireAncestry?: true`(types.ts)는 omo-senpi `engine-runners.ts admitProcessLaunch`가 붙입니다. 붙이는 조건은 `allowedProviders()`가 undefined가 아닐 때이고, fresh 실행과 respawn 모두에 붙습니다.
- `buildRpcSpawn`(spawn.ts) 동작:
  - `accepts = engineAcceptsSpawnedBy(engineVersion)`를 계산합니다.
  - `spec.requireAncestry === true`이고 `ancestryArgs`가 비어 있으면(엔진이 받지 않거나 부모가 없으면) `throw ancestryUnrecordedRefusal(detail)`로 끝냅니다.
  - detail 문자열은 두 가지입니다.
    - 부모가 없을 때: `"the child has no parent session to record"`
    - 엔진이 받지 않을 때: `` `${target} (engine version ${engineVersion ?? "unknown"}) does not accept --spawned-by` ``. 여기서 target은 launcher가 있으면 `prefixArgs[0] ?? command`, 없으면 `resolveRpcEntry()`입니다.
  - 이 거절은 기존 경고보다 먼저 일어납니다. 거절되지 않은 경우의 경고 동작은 그대로입니다.
- `ancestryUnrecordedRefusal(detail)`(provider-request-gate.ts)는 `RunnerError{kind:"model_unavailable", message, cause}`를 돌려줍니다.
  - cause는 `name="DelegationRefusedAncestryUnrecorded"`인 Error입니다.
  - message: `` `task.allowedProviders is set in omo.json, but ${detail}, so the child's provider gate could not tell it is a delegated task. The child is not started; upgrade senpi or remove task.allowedProviders.` ``
- `RpcProcessRunner.start`의 업스트림 순서는 `modelAdmission` → `buildSpawn` → `spawnChild`입니다. 따라서 거절은 spawn이 일어나기 전에 납니다.
- host 경로:
  - `open-session.ts`는 `spec.requireAncestry`를 보고 `requireSpawnedBy: true`를 넣습니다. 이 필드는 wire로 보내지 않습니다(session-transport.ts).
  - `session-client-opening.ts`는 `assertHostUsable` 바로 뒤, 클라이언트를 만들기 전에 검사합니다. 조건은 `requireSpawnedBy && (!engineAcceptsSpawnedBy(identity.engineVersion) || spawnedBy===undefined)`입니다.
  - 조건이 맞으면 `HostUnavailableError("capability",{fallbackAllowed:true, detail})`를 던집니다. 이때 open_session은 보내지 않습니다.
  - detail 문자열은 두 가지입니다.
    - `"task.allowedProviders is set and the child has no spawn ancestry to record"`
    - `` `task.allowedProviders is set and this host's engine (${v ?? "unknown"}) cannot record the child's spawn ancestry` ``
- index.ts의 export 변경(`refuseCompactionWhenEngineCannotEnforce`, `EngineRefusalProbe`)은 sibling -a 몫입니다.

## Upstream tests (spawn-ancestry.test.ts에 추가된 5건)
1. `CLI spawn demanding ancestry on $engine is refused exactly when the launched engine would drop it`: 기존 rows 표를 씁니다. 받지 않는 엔진이면 cause name이 위 이름이고, 받는 엔진이면 `--spawned-by`가 정확히 1개입니다.
2. `CLI spawn demanding ancestry with no parent to record is refused`: PINNED 엔진에서 부모 없음이면 거절됩니다.
3. `the process runner refuses a launch demanding ancestry before anything spawns`: SENPI_BIN이 구버전입니다. `start`가 거절되고 spawnChild는 호출되지 않습니다.
4. `host open_session demanding spawnedBy on $engine opens only when the host engine accepts it`: 거절은 `capability`이고 `fallbackAllowed=true`입니다. 거절 시 open_session 0건입니다.
5. `host open_session demanding spawnedBy with no ancestry to record is refused`: `capability`이고 open_session 0건입니다.

## Fork counterpart
| upstream | fork |
|---|---|
| types.ts `RpcRunnerSpec` | crates/omo/senpi-task/src/runners/types.rs:100 (`#[derive(Default)]`) |
| spawn.ts `buildRpcSpawn` | runners/rpc/spawn.rs:384 `build_rpc_spawn`, :389 `build_rpc_spawn_for_engine` (descriptor를 그대로 반환, 실패 경로 없음) |
| rpc-process.ts start | runners/rpc_process.rs:169 `start`; `BuildSpawn` 타입 :39; 기본 builder :125-132 |
| open-session.ts / session-client-opening.ts / session-transport.ts | 포크는 open_session JSON을 maho-cli가 직접 만듭니다. crates/maho-cli/src/cli/task_host.rs:333 `open_with_policy`, :369 probe, :371-373 designated-chain capability 거절(같은 모양의 선례), :388 `with_spawned_by(...)`; 그 함수는 runners/rpc_host/session_client_opening.rs:32 |
| HostUnavailableError("capability") | `HostSessionOpenError::Refused { code, session_path, retry_after_ms, message }` (rpc_host/session_open.rs:19) |
| provider-request-gate.ts | 포크에 없음. task-b(c9f0e76339)가 새로 만듭니다. 같은 계열의 거절은 child_model_scope.rs:141 `refuse_unlisted_child_model`(`RunnerError::caused_by(ModelUnavailable, msg, HostError{message:"DelegationRefusedProviderNotAllowed: …"})`) |
| engine-runners.ts `admitProcessLaunch` | 포크는 allowlist를 러너 안에서 처리합니다. `scope_rpc_spec`(child_model_scope.rs:168)을 rpc_process.rs:172(process), task_host.rs:479(host start), task_host.rs:176(host reattach)이 부릅니다 |
| engine-spawned-by.ts | runners/engine_spawned_by.rs:36 (업스트림 정규식과 같음: `-N`은 숫자만 허용) |

## Gap
1. `require_ancestry`가 없고, 이를 거절하는 경로가 없습니다(process·host 모두).
2. **선행 결함(코드로 확인함).** 아래 상태에서 그대로 이식하면 allowedProviders 사용자는 모든 process·host 위임이 거절됩니다.
   - `set_running_engine_version`(spawn.rs:184)은 정의만 있고 호출되는 곳이 없습니다(전체 grep 결과 0건). 그래서 `running_engine_version()`은 항상 `None`입니다.
   - 그 결과 네이티브 process 자식은 is_running_engine 분기(spawn.rs:247-254)에서 버전이 `None`이 되고 accepts=false로 판정됩니다. 지금도 `--spawned-by`가 빠지고 있습니다.
   - host의 `engineVersion`은 `engine_build_identity().text`이고 이 값은 `MHC_BUILD_VERSION`에서 옵니다. 주인 빌드처럼 `2026.12.17-omomeow2`이면 `-N` 파싱에 실패해 false가 됩니다.
   - 0단계가 이 결함을 고칩니다.
3. 포크에서 capability `Refused`를 process 러너로 넘기는 경로는 찾지 못했습니다(`fallback_allowed` grep 0건). 업스트림의 `fallbackAllowed:true`는 포크에서 거절로 끝납니다. 이 차이는 문서로만 남깁니다(추가 미확인).

## Implementation plan
**0단계 (선행 작업, 포크 전용 차이).** 같은 빌드의 엔진은 `--spawned-by`를 받는다는 것이 증명됩니다. 근거는 maho-cli args.rs:44/319가 그 플래그를 파싱하고, maho-rpc multi_session_host.rs:4176이 `spawnedBy`를 받는다는 점입니다.
- `crates/maho-cli/src/main.rs:22`의 `set_engine_version(...)` 바로 뒤에 아래를 넣습니다. engine_build_identity는 OnceLock이므로 반드시 set_engine_version 다음이어야 합니다.
  ```rust
  senpi_task::runners::rpc::spawn::set_running_engine_version(
      maho_core::engine_build_identity::engine_build_identity().text.clone());
  ```
  runtime.rs:153에도 set_engine_version 호출이 있습니다. 어느 경로가 실제 진입점인지는 구현자가 확인해야 합니다(미확인).
- `engine_spawned_by.rs:36`: 기존 비교 앞에 같은 빌드 판정을 추가합니다.
  ```rust
  if let (Some(v), Some(own)) = (version, crate::runners::rpc::spawn::running_engine_version())
      && base(v) == base(own) { return true; }   // base = split_once('+').map_or(s, |(c,_)| c)
  ```
  주석에는 "the same mhc build as this process provably accepts spawnedBy"를 남깁니다. 기존 테스트 rows는 전역 값을 설정하지 않으므로 영향이 없습니다.
- 확인할 것(미확인): default_extensions.rs:999 `native_rpc_options(executable, …)`에 넘기는 executable이 canonicalize된 `current_exe`여야 `is_running_engine`(spawn.rs:222)이 참이 됩니다. 아니라면 그 자리에서 canonicalize합니다.

**1. types.rs:100 `RpcRunnerSpec`**
- 필드를 추가합니다: `/// task.allowedProviders is set (omo#10378): a launch that would drop the child's spawn ancestry is refused. pub require_ancestry: bool,`
- 리터럴 생성 지점은 스크립트로 확인했을 때 모두 `..Default`/`..spec.clone()` 형태였습니다. 그래도 manager/runner.rs:277 `to_rpc_spec`와 manager/respawn.rs:273은 눈으로 한 번 더 확인합니다.

**2. 거절 생성자** (task-b의 provider_request_gate.rs가 있으면 그 파일에, 없으면 child_model_scope.rs의 `refuse_unlisted_child_model` 옆에 둡니다)
```rust
pub fn ancestry_unrecorded_refusal(detail: &str) -> RunnerError {
    let message = format!("task.allowedProviders is set in omo.json, but {detail}, so the child's provider gate could not tell it is a delegated task. The child is not started; upgrade senpi or remove task.allowedProviders.");
    RunnerError::caused_by(RunnerFailureKind::ModelUnavailable, message.clone(),
        HostError { message: format!("DelegationRefusedAncestryUnrecorded: {message}") })
}
```
`RunnerError::caused_by(kind, impl Into<String>, HostError)`의 정의는 runner_error.rs:21입니다.

**3. child_model_scope.rs:168 `scope_rpc_spec`**
- `let Some(allowed) = allowed else { return Ok(()) };` 바로 뒤에 `spec.require_ancestry = true;`를 넣습니다. upstream의 admitProcessLaunch에 해당하며 process·host·reattach 세 호출부를 모두 덮습니다.
- rustdoc에 "and the launch demands the child's spawn ancestry"를 덧붙입니다.

**4. spawn.rs**
- `build_rpc_spawn`과 `build_rpc_spawn_for_engine`의 반환 타입을 `Result<RpcSpawnDescriptor, RunnerError>`로 바꿉니다.
- 401행 `spawned_by` 계산 뒤에서 기존 `target_name` 계산(417-424)을 작은 클로저나 지역 함수로 끌어올립니다.
- 그다음 아래 검사를 넣습니다.
  ```rust
  if spec.require_ancestry && ancestry_args.is_empty() {
      return Err(ancestry_unrecorded_refusal(&match &spawned_by {
          None => "the child has no parent session to record".to_string(),
          Some(_) => format!("{} (engine version {}) does not accept --spawned-by", target_name(), target.engine_version.as_deref().unwrap_or("unknown")),
      }));
  }
  ```
- 경고 블록은 `target_name()`을 쓰도록 바꿉니다. 반환문 두 곳(445, 455)은 `Ok(...)`로 감쌉니다.
- `build_rpc_model_catalog_spawn`은 바꾸지 않습니다.

**5. rpc_process.rs**
- :39를 `pub type BuildSpawn = Arc<dyn Fn(&RpcRunnerSpec) -> Result<RpcSpawnDescriptor, RunnerError> + Send + Sync>;`로 바꿉니다.
- :131은 그대로 둡니다. `build_rpc_spawn`이 이제 Result를 돌려주므로 타입이 맞습니다.
- `start`(:190-191): 실행 순서를 `let descriptor = (self.build_spawn)(&spec).map_err(|error| error.failure)?;` → `(self.model_admission)(&spec)?;` → spawn으로 둡니다.
  - 권장: build를 admission보다 먼저 합니다. 포크의 admission은 `--list-models` 카탈로그 프로세스를 띄우기 때문입니다. 업스트림 순서(admission이 먼저)를 지키려면 build를 :191 자리에 그대로 두어도 됩니다. 어느 쪽이든 spawn_child보다 먼저 거절됩니다.
- 테스트 클로저 :700은 `Ok(RpcSpawnDescriptor{..})`로 감쌉니다.

**6. session_client_opening.rs (host 판정, 순수 함수)**
```rust
/// omo#10378: with task.allowedProviders set, a host that would drop `spawnedBy` never opens the child.
pub fn unrecorded_ancestry_host_refusal(spec: &RpcRunnerSpec, host_engine_version: Option<&str>) -> Option<String> {
    if !spec.require_ancestry { return None; }
    if rpc_child_ancestry(spec).is_none() { return Some("task.allowedProviders is set and the child has no spawn ancestry to record".into()); }
    (!engine_accepts_spawned_by(host_engine_version)).then(|| format!("task.allowedProviders is set and this host's engine ({}) cannot record the child's spawn ancestry", host_engine_version.unwrap_or("unknown")))
}
```

**7. maho-cli task_host.rs:371-373 바로 뒤** (designated-chain 거절과 같은 모양이고, RpcClient 생성(:374)·bind_client·open_session보다 먼저 실행)
```rust
if let Some(message)=session_client_opening::unrecorded_ancestry_host_refusal(&spec, info["data"]["engineVersion"].as_str()) {
    return Err(HostSessionOpenError::Refused { code: "capability".into(), session_path: path, retry_after_ms: None, message });
}
```

**8. maho-cli task_runners.rs**
- :681은 `build_rpc_spawn(spec, &runtime).map(native_profile)`로 바꿉니다.
- :705-708은 클로저가 `build(&spec)`를 그대로 반환하므로 타입만 바뀌고 코드는 그대로 둡니다.

**9. 기계적 수정 (BuildSpawn 클로저 → `Ok(...)`)**
- rpc_tests/rpc_process.rs:283,358,398,433,470,504
- rpc_tests/protocol_client.rs:56,299,341
- examples/native_foreground_drop.rs:181, native_provider_runner.rs:200, rpc_process_proof.rs:80
  - 157/176/46행은 `RpcModelAdmissionOptions`(CatalogSpawnBuilder)이므로 바꾸지 않습니다.
- `build_rpc_spawn(...)` / `build_rpc_spawn_for_engine(...)` 호출부에는 `.expect("spawn")`를 붙입니다: rpc_tests/spawn.rs 306~760의 약 20곳, workpool_admission_tests.rs는 해당 없음(with_spawned_by만 씀).
- maho-cli/tests/task_runners.rs:409, 562, 565, 608: `(&spec)` 뒤에 `.expect("native spawn")`를 붙입니다.

## Test plan
- **rpc_tests/spawn.rs** (rpc_tests/mod.rs의 `mod spawn;`으로 이미 등록됨)
  - `cli_spawn_demanding_ancestry_is_refused_exactly_when_the_launched_engine_would_drop_it`: :645의 rows·`senpi_bin`(:591)·`runtime`(:38)·`no_executable`(:50)·`ancestry_spec()`(:577)를 재사용하고 `require_ancestry: true`로 둡니다. 받지 않는 행이면 `Err(e)`이고 `e.cause.unwrap().message.starts_with("DelegationRefusedAncestryUnrecorded")`, kind는 ModelUnavailable입니다. 받는 행이면 `--spawned-by`가 1개입니다.
  - `cli_spawn_demanding_ancestry_with_no_parent_is_refused`: `parent_session_id=None`, `Some(PINNED)`, `with_executable`로 PINNED bin을 씁니다. 메시지에 "no parent session to record"가 들어갑니다.
- **rpc_tests/rpc_process.rs**
  - `the_process_runner_refuses_a_launch_demanding_ancestry_before_anything_spawns`:
    - `build_spawn`은 `build_rpc_spawn_for_engine(spec,&no_executable_runtime,Some("2026.10.24-3"))`로 주입합니다.
    - `spawn_child` 스파이는 `Arc<Mutex<Vec<String>>>`에 기록하고 `spawn_fake_child(&[])`를 반환합니다.
    - `model_admission`은 호출 플래그를 둡니다.
    - 단언: `start`가 `Err(f)`이고 `f.kind==ModelUnavailable`, `f.message.contains("does not accept --spawned-by")`, 스파이가 비어 있습니다. 5단계 권장 순서를 택했다면 admission이 호출되지 않았는지도 봅니다.
- **session_client_opening.rs `mod tests`**
  - `host_demanding_spawned_by_is_refused_exactly_when_its_engine_would_drop_it`: `Some("2026.10.25-2")`이면 None, `Some("2026.10.24-3")`/`Some("dev-build")`/`None`이면 Some("…cannot record…")입니다. `require_ancestry=false`이면 항상 None입니다.
  - `host_demanding_spawned_by_with_no_ancestry_is_refused`
  - 업스트림 테스트 4·5의 "open_session 0건"은 fake host 하네스가 필요해 단위 테스트로 표현할 수 없습니다. task_host.rs:374보다 앞에 return하는 위치를 코드 리뷰로 보장합니다.
- **child_model_scope.rs** (기존 tests 모듈): `scope_rpc_spec_demands_ancestry_only_with_the_list_set`. None이면 false, Some(list)이면 true입니다.
- **engine_spawned_by.rs**: 같은 빌드 판정 테스트는 전역 OnceLock 때문에 다른 테스트에 영향을 줍니다. 그래서 `fn accepts_with_own(version, own: Option<&str>)` 내부 함수를 분리해 순수 테스트로 만들 것을 권장합니다. 이 경우 `engine_accepts_spawned_by`는 이 함수에 `running_engine_version()`을 넘깁니다.

## Overlap and risks
- **task-b(c9f0e76339)**: 2단계 생성자의 위치만 이 작업에 의존합니다. provider_request_gate.rs가 머지돼 있으면 그 파일에 넣고, 없으면 child_model_scope.rs에 넣습니다. 나머지 단계는 독립입니다.
- **sibling -a (provider gate)**: provider_request_gate.rs를 같이 수정합니다. 함수를 추가하기만 하므로 충돌 위험은 낮습니다.
- **sibling -b (allowlist runners)**: maho-omo-task engine_runners.rs와 rpc_process.rs `start`(:170-191)를 같이 건드릴 가능성이 높습니다. `require_ancestry`는 `scope_rpc_spec` 한 곳에서만 설정하고, engine_runners에서 중복 설정하지 않도록 합의가 필요합니다.
- **같은 파일을 건드리는 다른 조각**: 12cacfca56, b7c46d9dd8, a2ee01cd20, 89b9f1a830, 1ca0ad2bfe가 rpc_process.rs·task_host.rs를 수정할 수 있습니다. c3c2ba7243("child's engine decides")은 engine 판정을 건드리므로 0단계와 겹칠 수 있습니다.
- **위험**:
  - 0단계 없이 1~8단계만 머지하면, allowedProviders를 쓰는 사용자 환경에서 process·host 위임이 전부 거절됩니다.
  - BuildSpawn 시그니처 변경으로 수정 지점이 많습니다(약 35곳). CI에서 테스트 타깃은 clippy `--all-targets`에서만 잡히므로 examples까지 꼼꼼히 확인해야 합니다.
  - fallbackAllowed 차이(Gap 3)는 docs/divergences.md에 기록할 것을 권장합니다.