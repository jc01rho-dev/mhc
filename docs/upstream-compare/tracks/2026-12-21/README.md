# 이식 트랙 (2026-12-21)

[2026-12-20 판정표](../../2026-12-20-commit-verdicts.tsv)에서 `port` 로 남은 업스트림 커밋 557건(senpi 242, omo 209, 업스트림 mhc 106)을
13개 트랙, PR 20개로 나눈 실행 목록이다. 판정표가 기준이고, 트랙 파일은 그 행을 옮겨 담은 작업 목록이다.
이식이 끝난 행은 판정표에서 `port` 를 `ported` 로 바꾸고 reason 에 포크 쪽 근거를 적는다.

## 파일 형식

트랙마다 `<트랙>.tsv` 하나. 앞 7열은 판정표와 같고 두 열을 더했다.

| 열 | 뜻 |
| --- | --- |
| `slice` | PR 하나로 낼 묶음. 트랙이 40건 아래면 트랙 이름 그대로다 |
| `intake` | 가져오는 방법. `clean`·`small` 은 `git cherry-pick -x`, `large` 와 `reimpl` 은 기능을 다시 구현한다. `reimpl` 은 senpi·omo 커밋이라 다른 저장소에서 체리픽할 수 없다. `dropped` 는 #524 에서 체리픽했다가 회귀로 뺀 업스트림 mhc 커밋이다 |

행은 `slice` 순, 그 안에서 업스트림 날짜 순이다.

## 나눈 기준

1. 트랙은 crate 열의 첫 크레이트로 정했다. 같은 업스트림 PR 번호(`(senpi#N)`, `(#N)`)를 가진 행은 다수가 속한 트랙으로 모았다(묶음 32개, 5행 이동).
2. 40건이 넘는 트랙은 30건 안팎의 조각으로 나눴다. 커밋 제목의 범위(`fix(<범위>):`)를 단위로 묶어 조각 크기를 맞췄고, 범위 하나가 30건을 넘는 rpc·게이트웨이는 제목의 주제어로 나눴다. 같은 PR 번호의 행은 한 조각에 둔다.
3. `intake` 는 `tools/upstream-intake.mjs` 를 origin/main fd9391dd1e 위에서 돌린 결과다.

## 조각

| 트랙 | 조각(PR) | 건수 | senpi | omo | mhc | 체리픽 | 주 크레이트 | 주제 |
| --- | --- | --- | --- | --- | --- | --- | --- | --- |
| core | `core-a` | 27 | 26 | 0 | 1 | 0 | maho-core, maho-ext-config-reload, maho-ext-goal | coding-agent, perf, reload, config, logs |
| core | `core-b` | 27 | 14 | 0 | 13 | 1 | maho-core, maho-cli, maho-ext-anthropic-subscription | core, session-holders, retry-fallback, maho-core, anthropic-subscription, agent-session |
| core | `core-c` | 27 | 25 | 0 | 2 | 1 | maho-core, maho-rpc, maho-interactive | session, compaction, lifecycle, rpc, sessions, auth |
| ai-agent | `ai-agent` | 36 | 33 | 0 | 3 | 2 | maho-ai, maho-agent, maho-core | - |
| ui | `ui` | 33 | 26 | 1 | 6 | 1 | maho-interactive, maho-tui, maho-core | - |
| rpc | `rpc-handoff` | 37 | 36 | 1 | 0 | 0 | maho-rpc, maho-cli, maho-core | 세대 교대·드레인·파크·stop |
| rpc | `rpc-identity` | 25 | 24 | 1 | 0 | 0 | maho-rpc, maho-ai | 내부 키 전달·자식 신원·동의/허가·기타 |
| mcp | `mcp` | 25 | 9 | 0 | 16 | 2 | maho-ext-mcp | - |
| builtins | `builtins-a` | 30 | 17 | 1 | 12 | 4 | maho-ext-compaction, maho-ext-goal, maho-core | compaction, goal, permission, auth, terminal, model-core |
| builtins | `builtins-b` | 30 | 20 | 0 | 10 | 0 | maho-ext-anthropic-subscription, maho-ext-api, maho-core | coding-agent, anthropic-subscription, extensions, todotools, ask-user, loop-guard |
| task | `task-a` | 27 | 0 | 23 | 4 | 0 | senpi-task, get-worker, maho-omo-ulw-loop | senpi-task, get-worker, maho-ulw-session, boulder-state, maho-gateway, other |
| task | `task-b` | 26 | 0 | 12 | 14 | 0 | maho-omo-task, maho-task, senpi-task | task, omo-senpi, maho-workflow, maho-ulw-loop, maho-task, kibitzer |
| misc | `misc-a` | 25 | 4 | 15 | 6 | 1 | omo-computer-session, maho-codemode, omo-config-core | computer, codemode, skills, evidence, sdk, maho-task |
| misc | `misc-b` | 24 | 5 | 12 | 7 | 0 | maho-tools, maho-cli, maho-codemode | other, rpc, grep, lsp-daemon, senpi-task, omo-native |
| memory | `memory` | 37 | 0 | 34 | 3 | 0 | maho-omo-memory, maho-memory, memory-core | - |
| gateway | `gateway-receipt` | 35 | 0 | 35 | 0 | 0 | maho-omo-gateway | 읽기 영수증·재실행·실패 매핑 |
| gateway | `gateway-send` | 23 | 0 | 23 | 0 | 0 | maho-omo-gateway | 전송 장부·keyed send·릴레이 |
| account-device | `account-device` | 25 | 3 | 18 | 4 | 2 | account-core, maho-machine-ops, device-service-core | - |
| omo-components | `omo-components` | 23 | 0 | 18 | 5 | 0 | maho-omo-feedback, maho-omo-onboarding, maho-omo-telemetry | - |
| assets | `assets` | 15 | 0 | 15 | 0 | 0 | assets | - |

체리픽으로 가져올 수 있는 커밋은 14건(clean 2, small 12)뿐이다. 나머지 543건은 판정 근거를 보고 포크 코드에 다시 구현한다.

## 순서

트랙끼리 크레이트를 공유하면 같은 파일을 고칠 수 있다. 공유가 없는 트랙은 처음부터 함께 돌리고, maho-core 를 건드리는 트랙은 core 뒤에 둔다.

| 차례 | 트랙 | 이유 |
| --- | --- | --- |
| 1 | memory, gateway, assets, omo-components, account-device | 다른 트랙과 겹치는 크레이트가 없거나 적다. gateway 는 rpc 와 maho-omo-gateway 를, account-device 는 misc 와 account-core 를 한두 행 공유한다 |
| 1 | core (core-a → core-b → core-c) | ai-agent·ui·rpc·builtins·task·misc 가 모두 maho-core 를 공유한다. 세 조각은 같은 크레이트라 차례로 낸다 |
| 2 | ai-agent, ui, rpc, mcp | core 가 머지된 뒤. 서로는 maho-core·maho-ai·maho-interactive 몇 행만 겹친다 |
| 3 | builtins, task, misc | 확장·작업·CLI 가 core·rpc·mcp 위에 올라간다 |

## 범위 밖

- 판정표를 만든 뒤 업스트림 mhc 에 들어온 커밋 4건(37ccb6319d, 2627a6ac8b, b0e8b9b3b3, 37cdc3bcfd, upstream/main 37cdc3bcfd 기준)은 판정이 없어 넣지 않았다. 다음 인테이크에서 판정한다.
- senpi·omo 는 판정표의 끝(senpi v2026.12.20, omo v5.1.165) 이후를 보지 않았다.
