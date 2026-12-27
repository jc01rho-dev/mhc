# CI, install and release

Moved verbatim from `AGENTS.md` so the always-loaded agent context stays small.

## REMOTE BUILD ON GITHUB ACTIONS
The repo is public, so GitHub-hosted runners are unmetered. `.github/workflows/ci.yml` runs `cargo clippy --workspace --all-targets -D warnings` on Linux, macOS and Windows, builds `maho-cli`, and runs the whole nextest suite in 6 Linux crate shards and 3 Windows crate shards in parallel (`scripts/ci-shard.py` puts every workspace member in exactly one shard, balanced by test-file count), each on a fresh VM. Nothing is shared with other sessions.

```bash
scripts/gh-verify.sh --quick     # compile + lint only (cargo fmt, clippy --all-targets); no tests
scripts/gh-verify.sh             # push HEAD + local changes to verify/<user>-<ts>, wait, print per-job result
scripts/gh-verify.sh --keep      # keep the verify/* branch afterwards
scripts/gh-verify.sh --no-wait   # print the run URL and return
```

- It snapshots HEAD plus staged, unstaged and untracked files into one commit with a temporary index; the local branch and working tree are untouched. It exits non-zero when any job fails and prints the failed step logs.
- Fix compile and lint errors with `--quick` first: one job instead of twelve. The full run stays required before a merge.
- A draft PR runs clippy and the light checks only; marking it ready (`gh pr ready`) starts the full run on the same head. The required `tests` check appears only in a run that ran the tests, so a draft run alone never makes the PR mergeable.
- When clippy fails on a PR or a `verify/**` branch, it cancels the rest of the run, so clippy itself can end as "cancelled" too: look for its failed step, or read the end of the `gh-verify.sh` output. Fix clippy first; a cancelled test job says nothing about the tests.
- CodeQL runs from `.github/workflows/codeql.yml`: Rust weekly on `main` (about 2.5 hours; on demand with `gh workflow run codeql.yml`), the other languages on every PR. Keep CodeQL default setup disabled in the repository settings, or GitHub rejects this workflow's uploads.
- Pushes use the repo owner's gh account (`Indosaram`, the globally active gh account).
- Build cache: `Swatinem/rust-cache` per job, saved only on `main` (other refs cannot see their own caches after the run, but can read main's). Workspace crates are never cached, so most of a build is compiling them; that is the floor caching cannot remove. sccache with the Actions cache backend was tried (2026-10-19) and was slower: per-object uploads plus 429 rate limiting dropped 40-55% of writes. Warm the release cache with `gh workflow run release.yml --ref main` (no tag).
- Tests that compare against upstream read a pinned senpi checkout at `~/code/senpi`. CI clones `code-yeongyu/senpi` at `SENPI_PIN` (must match `tools/golden/pin.mjs`) and runs `bun install`.
- Live model QA needs private-network access, so it still runs locally.
- Builds/tests run only after all code work, once, on the merged result. Machine names and commands for the private build hosts stay out of this public repo; they live in the gitignored `.omo/build-hosts.local.md`.

## INSTALLING mhc (dev build via CI)
When the user asks to (re)install mhc, run `scripts/gh-install.sh` from the checkout to install. It snapshots HEAD plus local changes to a temporary `build/YYYY.MM.DD-N` branch, `.github/workflows/mhc-binary.yml` builds `cargo build --release -p maho-cli --bin mhc` with that version as `MHC_BUILD_VERSION`, and the script downloads the `mhc-linux-x86_64` artifact into `~/.local/share/mhc/mhc` (symlinked from `~/.local/bin/mhc`), checks `mhc --version`, and deletes the branch. N counts installs made that day. It blocks until the run finishes; run it in the background and wait on its exit. Linux x86_64 only; `scripts/install-dev.sh` is the local-build fallback, used only when the user asks for it.

## RELEASES
Push a `v<version>` tag (e.g. `git tag v2026.10.18 && git push origin v2026.10.18`); `.github/workflows/release.yml` builds `mhc` and its sibling binaries (ast-grep-mcp, lsp-daemon, omo-git-bash, senpi-desktop-engine) for linux-x86_64, macos-aarch64 and windows-x86_64 with `MHC_BUILD_VERSION=<version>`, materializes the omowright browser runtime, stages the self-contained directory with `tools/package-native.mjs --skill-source latest`, verifies it, and publishes `mhc-<target>.tar.gz` (Windows: `mhc-windows-x86_64.zip`, `.exe` siblings) plus `.sha256` as a GitHub Release. Asset names carry no version so `releases/latest/download/mhc-<target>.tar.gz` always resolves; `install.sh` and `install.ps1` (the README one-liners) depend on that. The Windows package is built by `.github/workflows/release-windows.yml` from the same tag and added to the release once `release.yml` has created it, so a Windows failure or delay never holds back the other platforms; until then `install.ps1` takes the newest release that carries the Windows files. Re-run for an existing tag with `gh workflow run release.yml -f tag=<tag>` and `gh workflow run release-windows.yml -f tag=<tag>` (assets are replaced).
