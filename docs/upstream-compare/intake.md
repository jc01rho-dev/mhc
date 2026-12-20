# 업스트림 mhc 인테이크

업스트림 mhc(Indosaram/mhc)는 브랜치째 머지하지 않는다. 업스트림이 `crates/omo` 를 지웠고, 같은 senpi·omo 변경을
양쪽이 따로 이식해서 트리 전체 머지 충돌이 1,460파일(2026-12-20)까지 늘었기 때문이다. 대신 업스트림 커밋을 하나씩
포크 main 위에 3-way 로 다시 얹어 보고, 그 결과로 가져오는 방법을 정한다(주인 결정, 2026-12-20).

## 분류

`tools/upstream-intake.mjs` 가 커밋마다 `git merge-tree --write-tree --merge-base=C^ <main> C` 를 돌린다.
`git cherry-pick C` 가 하는 3-way 머지와 같은 계산이고, 작업 트리는 건드리지 않는다.

| 분류 | 뜻 | 처리 |
| --- | --- | --- |
| clean | 충돌 없이 붙는다 | `git cherry-pick -x` 로 가져온다 |
| small | 내용 충돌뿐이고 충돌 덩어리가 2개 이하다 | 체리픽한 뒤 그 덩어리만 푼다 |
| large | 덩어리가 더 많거나, 포크가 지웠거나 없는 파일을 건드린다 | 판정표의 port 행으로 기능을 다시 구현한다 |
| fork-owned | `.github/workflows`, `scripts/gh-*.sh`, `AGENTS.md`, `CONTRIBUTING.md` 를 건드린다 | 업스트림에서 가져오지 않는다 |

건너뛰는 커밋:

- 판정표(`*-commit-verdicts.tsv`)가 `n/a`·`already-present`·`ported` 로 판정한 커밋
- 포크 커밋 메시지가 이미 인용한 커밋: `(cherry picked from commit <sha>)` 나 `up:<sha>`

체리픽은 반드시 `-x` 로 해서 출처를 남긴다. 그래야 다음 실행이 그 커밋을 건너뛴다.

## 실행

```bash
git fetch upstream
bun tools/upstream-intake.mjs --tsv /tmp/intake.tsv              # 분류만
bun tools/upstream-intake.mjs --apply task/upstream-intake-<날짜>  # clean 커밋을 새 브랜치에 체리픽
```

- 시작점은 `docs/upstream-compare/intake-from` 의 커밋이다(그 커밋은 제외). 지금 값 `45eea1344d` 는 2026-12-11 기준선의
  업스트림 head 이고, 그 앞 구간은 기준선과 이후 이식 캠페인이 처리했다.
- `--apply` 는 깨끗한 체크아웃(워크트리)에서만 돈다. 순서대로 얹다가 앞서 빠진 커밋 때문에 멈추는 체리픽은 취소하고
  `stopped` 로 보고하고, 이미 같은 변경이 있으면 `already-applied` 로 보고한다.
- 텍스트로 깨끗하게 붙어도 빌드는 CI 가 확인한다. 가져온 묶음은 평소처럼 PR, CI, merge-gate 를 거친다.
- 새 업스트림 커밋 가운데 large 로 남은 것은 판정표에 행을 더해 `port` 나 `n/a` 로 판정한다.

## 처음 실행한 결과 (2026-12-20)

`45eea1344d..upstream/main` 에서 449커밋 가운데 310건은 판정표나 인용으로 건너뛰었고, 139건을 분류했다.
clean 11, small 32, large 96, fork-owned 0 이다. 판정표 port 135건만 보면 clean 11, small 32, large 92 이다.
