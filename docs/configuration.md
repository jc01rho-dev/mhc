# Configuration

mhc shares OmO's on-disk configuration: by default it reads and writes the same files the
TypeScript OmO on senpi uses, so an existing OmO setup (providers, models, auth, agents) works
without copying anything. Only the environment-variable prefix stays mhc's own (`MAHO_`).

## Locations

| Path | Contents |
| --- | --- |
| `~/.omo/agent/` | The agent directory. Override with `MAHO_CODING_AGENT_DIR` (also accepted: `SENPI_CODING_AGENT_DIR`, `PI_CODING_AGENT_DIR`, `OMO_CODING_AGENT_DIR`). |
| `~/.omo/agent/settings.json` (or `settings.jsonc`) | Global settings: default provider/model/thinking level, theme, packages, retry, terminal, permissions, ... `/settings` edits it. |
| `~/.omo/agent/models.json` | Custom providers and models (`providers.<id>.baseUrl`, `api`, `apiKey`, `models[]`); providers listed in `disabledProviders` are hidden. `mhc --list-models` shows the merged catalog. |
| `~/.omo/agent/auth.json` | Stored API keys and OAuth credentials (`/login`, `/logout`). |
| `~/.omo/agent/keybindings.json` | Keybinding overrides (`/hotkeys` lists the current bindings). |
| `~/.omo/agent/trust.json` | Saved project-trust decisions (`/trust`). |
| `~/.omo/agent/mcp.json` | MCP servers; also read from `<project>/.omo/mcp.json`, `<project>/.mcp.json` and `<project>/.claude/.mcp.json` (the project files only when the project is trusted). |
| `~/.omo/agent/sessions/` | Session transcripts, one directory per project. Override with `--session-dir` or `MAHO_CODING_AGENT_SESSION_DIR`. |
| `~/.omo/agent/skills/`, `prompts/`, `themes/`, `extensions/` | User skills, prompt templates, themes and extension markers. |
| `~/.omo/omo.jsonc` (or `omo.json`) | OmO harness config: `agents`, `categories`, `task`, `memory`, `team_mode`, ... The JSON Schema ships as `omo.schema.json` beside the binary. |
| `<project>/.omo/settings.json` | Project settings overrides (used only when the project is trusted). |
| `<project>/.omo/` and the legacy `<project>/.pi/` | Project `skills/`, `prompts/`, `themes/`, `extensions/` and `hooks/` (loaded only when the project is trusted). |
| `<project>/.omo/omo.jsonc` | Project OmO config, merged over the user file; the nearest ancestor directories are searched. |
| `<project>/AGENTS.md`, `CLAUDE.md` | Project instructions (disable with `--no-context-files`). |

`mhc doctor` reports which omo config files were loaded, the trust state of the current project and
whether every category resolves to an available model.

If you keep a separate agent directory (for example `MAHO_CODING_AGENT_DIR=~/.maho/agent`),
`mhc import-omo` copies settings, models, keybindings, auth and sessions over from `~/.omo/agent`.

## Keys only the user config may set

A project `omo.jsonc` is written by whoever wrote the repository, so mhc never lets one choose a
program to run, a network destination that receives your data, or a credential. These keys are read
only from `~/.omo/omo.jsonc`. In a project file (any `.omo/omo.jsonc` in the working directory or a
parent, at its top level, in its harness blocks such as `[native]` and in its `profiles`) they are
dropped when the file loads, whatever the project-trust decision. A startup notice and `mhc doctor`
name each dropped key, and the setting stays as the user config, or the default, has it.

| Key | What it chooses |
| --- | --- |
| `computer.engine_path` | The program mhc launches for computer use |
| `git_master.git_env_prefix` | Environment variables put in front of the git commands the git-master skill runs; `GIT_PAGER`, `GIT_EDITOR`, `GIT_SEQUENCE_EDITOR` or `GIT_SSH` name the program git runs |
| `memory.sync.remote` | The git remote the memory repository is pushed to |
| `memory.agents.<name>.sync.remote` | The same, for one memory agent |

A second group is a safety control the user relies on, which a project could otherwise switch off:

| Key | What it controls |
| --- | --- |
| `memory.reflection.sandbox` | The OS sandbox around the memory reflection and facts children |
| `memory.reflection.merge` | Whether a reflection run's branch waits for a manual merge (`integration`) or is merged |
| `memory.write_notice.enabled`, `memory.soul.edit_notice` | The notices that memory was written and that the soul was edited |
| `task.isolation.enabled` | Whether delegated tasks run in an isolated copy of the workspace |
| `task.isolation.apply` | Whether an isolated task's changes are applied to the workspace by themselves |
| `computer.stop_hotkey` | The chord that stops computer use |
| `computer.allow_host_relay_only_stop` | Whether a session may rely on the host relay alone to stop |
| `computer.audit_log.enabled` | The audit trail of computer actions |

`memory.agents.<name>` overrides the `memory` keys per agent, so `memory.agents.<name>.reflection.sandbox`
and the keys beside it are on the list too.

`omo.jsonc` has no credential key; credentials live in `~/.omo/agent/auth.json`. A project can still
set everything else, including the instruction text of `agents.<name>.prompt`,
`agents.<name>.prompt_append` and `categories.<name>.prompt_append`: that text steers the model the
way `AGENTS.md` does and names no program, destination or credential. Model references (`model`,
`models`) only pick among the providers you have already configured.

## Lists that add up across layers

A value a project `omo.jsonc` sets replaces the same value from your user file, except for a few
lists that add up: `disabled_skills`, `mcp.disabled_builtins` and `exclude_models` (the
`provider/model` patterns delegated tasks never pick) hold the entries of every layer. A project
can add to them and can never remove what your `~/.omo/omo.jsonc` lists.

## MCP servers declared by a skill

In a skill's `mcp.json` sidecar or `SKILL.md` frontmatter, `timeout` sets the deadline
for each MCP request, in milliseconds. Use a positive number no greater than
`2147483647`; an invalid value leaves the default in effect. If the declaration also
sets the native `requestTimeoutMs`, that setting takes precedence in the built-in MCP service.
The request deadline does not extend the connection deadline.

Use `type: "sse"` for a legacy server that advertises a message endpoint on a GET
event stream. The client posts messages to that same-origin endpoint and reads replies
from the stream. For Streamable HTTP servers, use `type: "http"` or just `url`.
These skill settings do not grant access to environment variables or credentials.

## Ultrawork keyword activation

In either native build profile, add this to your user or project `omo.jsonc` to stop `ulw`,
`ultrawork`, and their mass aliases from activating ultrawork automatically:

```jsonc
{
  "keyword_detector": {
    "disabled_keywords": ["ultrawork"]
  }
}
```

- `disabled_keywords` is a denylist. It wins even if the same mode is in `enabled_expansions`.
- `enabled_expansions` is an optional allowlist. Omit it to keep the default, or use `[]` to allow
  no expansions. If set, it must include `ultrawork` for the keyword to activate the mode.
- The shared lists also accept `team`, `hyperplan`, and `hyperplan-ultrawork`; those entries do
  not activate separate modes in mhc.

The settings may also appear under `"[native]"` and in a named profile. Later config layers
replace each list they specify, not the entire `keyword_detector` object. The launch flag
`--ultrawork-disabled` can still disable activation regardless of the lists; the OmO build
also has `--omo-senpi-ultrawork-disabled`. These settings do not block ordinary prompt
delivery or explicit skill invocation.

## Session retention

Sessions are kept forever by default. Set `sessionRetentionDays` in `settings.json` to a whole number
from 1 to 36500 to delete idle `*.jsonl` sessions older than that many days from the default
sessions directory at startup (a custom `--session-dir` is never pruned). Other values (0, negative,
fractional) are rejected with a warning and nothing is pruned. Running sessions are protected by a
`<session>.jsonl.lock` sidecar file and are skipped. Note: OmO does not acquire mhc's `.jsonl.lock`
sidecar lock, so an idle session open only in OmO older than `sessionRetentionDays` could be pruned if
retention is enabled.

## Evidence retention

QA artifacts (screenshots, logs, transcripts) go under the project's `.omo/evidence/`. At session
start, every folder there whose newest file is older than `evidence.retention_days` (default 30) is
deleted; each `ulw/<session>` folder ages on its own. Set it to `0` to keep everything:

```jsonc
{
  "evidence": {
    "retention_days": 14
  }
}
```

The sweep never follows symlinks (a linked `.omo` or `.omo/evidence` stops it) and never runs in the
home directory or a directory that contains it. When a config file or value fails to load, the sweep
is skipped rather than falling back to the default. Disabling the `ulw-loop` extension disables the
sweep too. The first ulw-loop state write also creates `.omo/evidence/.gitignore` (`*`) when none
exists, so untracked evidence stays out of `git status`.

## Settings reference

The following settings can be configured in `~/.omo/agent/settings.json` (or `.omo/settings.json` in trusted project roots):

| Setting | Type | Default | Description |
| --- | --- | --- | --- |
| `permissionPreset` | string | `"full-access"` | Permission preset for tool execution. Available presets: `full-access` (default, as upstream; unrestricted tool execution without confirmation), `guarded` (allows actions within project and mhc-owned directories, asks before accessing external paths or credential files in interactive mode, refused in headless mode), `workspace`, `accept-edits`, `auto`, `read-only`, `ask`. |
| `bashEnvScrub` | boolean | `true` | When true, scrubs secret-looking environment variables (`*_TOKEN`, `*_KEY`, `*_SECRET`, `*_AUTH`, `DATABASE_URL`, etc.) from model-run commands (bash tool, terminal bash and monitor, eval kernel). Set to `false` to restore upstream unscrubbed environment inheritance. |
| `bashEnvPassthrough` | string[] | `[]` | List of environment variable names to pass through to model commands even if their names match secret patterns. E.g. `["GITHUB_TOKEN", "MY_API_KEY"]`. |
| `bashSandbox` | string | `"off"` | Opt-in OS-level write-confinement sandbox for the bash tool and the terminal bash and monitor tools. Values: `"off"` (default; unconfined execution), `"auto"` (enables sandbox if platform runner is available), `"required"` (fails closed if sandbox runner is not available). Uses `bwrap` on Linux and `sandbox-exec` on macOS. On Linux, Ctrl+C sent to a sandboxed session does not reach the command; stop it with `kill_bash`. |
| `providerRiskConsent` | object | `{}` | Map of provider IDs (or `<provider>:rotation`) to ISO timestamp strings recording user risk consent for first-party-impersonating providers or multi-account rotation. Recorded via `/login <provider>` interactively or `mhc auth consent <provider>`. |
| `sessionRetentionDays` | integer | unset | Days to retain idle session transcripts before automatic pruning at startup (1 to 36500). Unset means keep forever. |
| `enableInstallTelemetry` | boolean | `false` | Opt-in flag to enable install telemetry. When false (default), no install telemetry is sent. |
| `autoUpdate` | boolean | `true` | An interactive session looks for a newer release at every startup and every few minutes while it runs, and installs it in the background. Only signed releases are installed, and only into an install made by the release installer; new sessions use the new version and running sessions keep theirs. Set to `false` to only show the "Update Available" notice and update with `mhc update`. `--offline`, `PI_OFFLINE` and `PI_SKIP_VERSION_CHECK` skip the check entirely. |

## Claude Fable execution gate

mhc ships the Claude Fable models the way upstream does: catalog rows, prompt presets, and the Fable
rungs in the builtin category, agent and model-profile chains (the `architect` category defaults to
Claude Fable 5.2 at `xhigh`). By default none of them runs. The gate is one omo.json(c) setting:

```jsonc
{
  "model_policy": {
    "block_fable": true // the default; set false to let Fable models run
  }
}
```

While it is on:

- A routing chain (task categories, builtin agents, model profiles, round-robin `models`, and the
  runtime retry chain) treats a Fable rung like a model whose provider has no login and moves to the
  next rung. A chain made only of Fable rungs, such as the builtin `architect` category, is
  unavailable until the gate is off or `categories.architect.model` names another model.
- A direct selection is refused with a one-line message naming `model_policy.block_fable`: `/model`
  and model cycling, a task `model` pin, a `model_profile` pin, and an omo.json `model` that points
  at a Fable id.
- A request that still reaches a Fable model (for example a session started with `--model` on one,
  or a model whose `upstream_model_id` names a Fable id) fails before any provider is contacted, with
  the same message.

The setting follows the usual omo.json(c) layering (user, project, `[senpi]`, profile). mhc reads it
when it loads the omo config at session start and on each live reload. The MIT build
(`--no-default-features`) does not read `model_policy`; there the gate is always on.

## Environment variables

Prefixed variables are looked up as `MAHO_<NAME>`, then `SENPI_<NAME>`, then `PI_<NAME>`, then `OMO_<NAME>`; the first
one that is set wins. The table uses the canonical spelling shown by `mhc --help`.

| Variable | Effect |
| --- | --- |
| `MAHO_CODING_AGENT_DIR` | Agent directory (default `~/.omo/agent`). Also recognized as `OMO_CODING_AGENT_DIR`, `SENPI_CODING_AGENT_DIR`, `PI_CODING_AGENT_DIR`. |
| `MAHO_CODING_AGENT_SESSION_DIR` | Session storage directory (overridden by `--session-dir`). |
| `MAHO_MEMORY_HOME` | Root of the persistent memory store (default `~/.omo/memory`). |
| `PI_OFFLINE` | `1`/`true`/`yes` disables startup network operations (same as `--offline`). |
| `PI_PACKAGE_DIR` | Override the package directory (resources beside the executable). |
| `OMO_SENPI_SKILLS_ROOT` | Override the builtin skills root (default `<executable dir>/skills`). |
| `OMO_SENPI_DISABLED` | Disable the OmO feature layer. |
| `PI_RULES_DISABLED`, `PI_RULES_MAX_RULE_CHARS`, `PI_RULES_MAX_RESULT_CHARS` | Builtin rules switch and size caps. |
| `PI_TELEMETRY` | Override install telemetry when set to `1`/`true`/`yes` (force enable) or `0`/`false`/`no` (force disable), taking precedence over the `enableInstallTelemetry` setting. |
| `DO_NOT_TRACK` | Standard privacy variable: `1`/`true`/`yes` disables all telemetry and usage event dispatch across all subsystems. |
| `OMO_DISABLE_POSTHOG` | `1`/`true`/`yes` explicitly disables OmO PostHog telemetry event dispatch. |
| `OMO_SEND_ANONYMOUS_TELEMETRY` | `0`/`false`/`no` opts out of anonymous telemetry collection. |
| `OMO_CODING_AGENT_DIR` | Legacy / compatibility alias for `MAHO_CODING_AGENT_DIR` to override the agent directory. |
| `PI_SHARE_VIEWER_URL` | Base URL for `/share`. |
| `<PROVIDER>_API_KEY` | Provider credentials: `ANTHROPIC_API_KEY`, `OPENAI_API_KEY`, `GEMINI_API_KEY`, `DEEPSEEK_API_KEY`, `OPENROUTER_API_KEY`, `AWS_*` for Bedrock, `AZURE_OPENAI_*`, ... `mhc --help` lists all of them. |

Credentials for a built-in provider resolve in this order: `--api-key` (runtime override), the
stored credential in `auth.json` (a value may be a `!command` that prints the key), then the
provider's environment variable. Custom providers in `models.json` carry their own `apiKey`.

A `!command` may ask for a password on the terminal. It has 30 seconds; one that takes longer is ended
and not started again until mhc is restarted, and the error names it.
