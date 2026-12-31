# CLI reference

`mhc --help` is the authoritative list; this page groups it and adds the subcommands that the
top-level help does not print. Source: `crates/maho-cli/src/cli/help.txt` and the dispatch in
`crates/maho-cli/src/main.rs`.

```text
mhc [options] [--] [@files...] [messages...]
```

With no prompt `mhc` opens the interactive TUI. `@path` attaches a file or image to the first
message; every other positional argument is a message.

## Subcommands

| Command | Purpose |
| --- | --- |
| `mhc install <source> [-l]` | Install an extension package (`npm:`, `git:`, URL or local path) and add it to settings. `-l` writes project settings (`.omo/settings.json`). |
| `mhc remove <source> [-l]` / `mhc uninstall` | Remove a package and its source from settings. |
| `mhc update [source\|self\|mhc]` | Update mhc, extensions or model catalogs (`--self`, `--extensions`, `--models`, `--all`). |
| `mhc list` | List installed packages from settings. |
| `mhc config [-l]` | TUI to enable/disable package resources; Tab switches global/project scope. |
| `mhc auth check --provider <p>` | Check provider readiness (`--json`, `--credentials`, `--no-refresh`). |
| `mhc auth print-api-key --provider <p>` | Print the resolved API key for an external client. |
| `mhc auth print-bearer-token --provider <p>` | Print an OAuth bearer token, refreshing it when expired (`--min-expiry <duration>`). |
| `mhc auth consent <provider> [--rotation] [--revoke] [--yes]` | Record (or with `--revoke` remove) user risk acknowledgement for first-party-impersonating providers (`anthropic` with OAuth subscription tokens, `anthropic-subscription`, `chatgpt-subscription`, `github-copilot`, `kimi-coding`, `devin`, `cursor`) or for automatic multi-account rotation (`--rotation`). Stored as `providerRiskConsent.<provider>` in global settings. In non-interactive environments, `--yes` is required. |
| `mhc import-omo [--from <dir>] [--force]` | Copy `settings.json`, `models.json`, `keybindings.json`, `auth.json`, `sessions/` and linked user-extension markers from an OmO agent directory (default `~/.omo/agent`) into the active agent directory. Only needed when the active directory is not `~/.omo/agent` (for example with `MAHO_CODING_AGENT_DIR` set); source and destination must differ. |
| `mhc doctor` | Read-only diagnostics: omo config load, project trust, category models and packaged resources. |
| `mhc doctor --fix [--dry-run]` | Release reflection locks left behind by runs whose launcher, supervisor and child died (also an unreadable run ledger or a torn `active.lock`), reclaim runtime locks whose owner is gone and remove orphaned reflection worktrees, on every memory identity (omo build only; `--dry-run` prints what would change). A queued reflection request stays in `pending.json` for the next session. |
| `mhc ulw-loop <command>` | The ulw-loop goal ledger (`create-goals`, `status`, `criteria`, `record-evidence`, `checkpoint`, ...). `mhc ulw-loop help` prints the full usage. |
| `mhc gateway list [--json]` / `mhc gateway send <session> <message…> [--steer] [--from <user>]` | MIT profile only (`--no-default-features`): list the live sessions that accept gateway messages, or deliver a message into one (session id, name or unique id prefix). See docs/MIT-PROFILE.md. |
| `mhc schedule <command>` | Schedule and manage background task executions. |
| `mhc models discover` | Discover and test available model provider endpoints. |
| `mhc senpi-install` | Install or uninstall the Senpi companion plugin for editor integration. |
| `mhc host <ensure\|status\|stop\|handoff>` | Get, inspect or end the shared RPC host daemon; one JSON line per call. |
| `mhc remote <verb> [--json]` | Devices and sessions on your other devices, through this device's device service (omo's, or mhc's open `mhc-relayd`): `status`, `devices`, `sessions [--device D] [--project P] [--state S]`, `enable`/`disable`, `control [on\|off]`, `wake [on\|off\|default]`, `send <device>/<session> <text> [--steer\|--follow-up]`, `model`, `interrupt`, `close [--force]`, `bootstrap` (key, `relayd.json`, always-on units) and `daemon` (run `mhc-relayd`). Exit codes: 0 ok, 1 failed, 2 usage, 3 unavailable. `mhc remote help` prints the usage. See docs/remote.md. |
| `mhc sync status [--json]` | This device's memory sync, read-only: the account, this device's join and switch, the account's devices, pending join requests and whether an engine runs here. Each section reports its own failure; exit 1 when none could be read. |
| `mhc login [--name N]` / `mhc whoami` / `mhc logout [--forget-key]` | This device's key for remote sessions, in local mode (no hosted sign-in). |

`install`, `remove`, `update`, `list`, `config`, `auth`, `import-omo`, `doctor`, `remote`, `sync`,
`login`, `whoami` and `logout` accept `--help`;
`host` prints its usage on an unknown argument.

`app-server` has been removed. Use `mhc --mode rpc` for process integration over stdin/stdout.
This is not a drop-in replacement for the Codex app-server protocol; clients must use the mhc RPC protocol.

Project trust: `--approve` / `-a` trusts project-local files (`.omo/`, project extensions, hooks,
language servers and formatters in `node_modules/.bin`) for one run, `--no-approve` / `-na`
ignores them. `/trust` in the TUI saves the decision.

The TUI asks for a trust decision when the project holds settings, MCP or LSP config,
extensions, skills, prompts, themes, `SYSTEM.md` or `APPEND_SYSTEM.md` in `.omo/` (or the legacy
`.pi/`), an MCP file (`.mcp.json`, `.claude/.mcp.json`), Claude Code commands or skills
(`.claude/commands`, `.claude/skills`), `.agents/skills`, or a `node_modules/.bin` directory in the
project folder or a parent. Other runs treat such a project as untrusted until a decision is saved,
`--approve` is passed or `defaultProjectTrust` allows it.

The TUI asks for a trust decision when the project holds settings, MCP or LSP config, a `loop.md`,
extensions, skills, prompts, themes, `SYSTEM.md` or `APPEND_SYSTEM.md` in `.omo/` (or the legacy
`.pi/`), agent definitions in `.omo/agents` (`.pi/agents` is not read), an MCP file (`.mcp.json`),
Claude Code commands or skills (`.claude/commands`, `.claude/skills`), `.agents/skills`, or a
`node_modules/.bin` directory in the project folder or a parent. Other runs treat such a project as untrusted until a
decision is saved, `--approve` is passed or `defaultProjectTrust` allows it.

## Main options

| Area | Flags |
| --- | --- |
| Model | `--provider <name>`, `--model <pattern>` (`provider/id`, optional `:<thinking>` suffix), `--thinking off\|minimal\|low\|medium\|high\|xhigh\|max`, `--models <patterns>` (the session's model scope: startup choice, model selectors and Ctrl+P cycling are limited to the matches, globs allowed), `--api-key <key>`, `--list-models [search]` |
| Mode | `--print` / `-p` (one shot), `--mode text\|json\|rpc`, `--tui-mode regular\|fullscreen`, `--offline` |
| Sessions | `--continue` / `-c`, `--resume` / `-r`, `--session <path\|id>`, `--attach <address>` (needs `--session <ref>`), `--session-id <id>`, `--fork <path\|id>`, `--session-dir <dir>`, `--no-session`, `--name` / `-n <name>`, `--export <file> [out.html]` |
| Tools | `--tools` / `-t <list>` (allowlist), `--exclude-tools` / `-xt <list>`, `--no-tools` / `-nt`, `--no-builtin-tools` / `-nbt` |
| Permissions | `--permission <rules>` (`tool=action` or `tool:pattern=action`, separated by commas; repeatable, see [Permission flags](#permission-flags)), `--permission-preset <name>` |
| MCP | `--mcp-config <file>` (MCP servers for this session only, from one JSON file; see [Session MCP servers](#session-mcp-servers)) |
| Prompt | `--system-prompt <text>`, `--append-system-prompt <text\|file>` (repeatable), `--no-context-files` / `-nc` (skip `AGENTS.md` / `CLAUDE.md`) |
| Resources | `--extension` / `-e <path>`, `--no-extensions` / `-ne`, `--skill <path>`, `--no-skills` / `-ns`, `--prompt-template <path>`, `--no-prompt-templates` / `-np`, `--theme <path>`, `--use-theme <name>`, `--no-themes` |
| RPC host | `--multi-session`, `--listen <stdio://\|unix://path>`, `--session-runtime in-process\|worker` |
| Misc | `--verbose`, `--list-tips`, `--version` / `-v`, `--help` / `-h` |

Extensions can register more flags; they are listed at the end of `mhc --help`.

### Permission flags

Every `--permission` on the command line counts, in order, as if the rules stood in one value; the
last matching rule wins. A later flag can add rules, also an exception to an earlier one
(`--permission bash=deny --permission "bash:git status=allow"`), but it never lifts an earlier deny:

- When it contradicts the deny (`--permission bash=deny --permission bash=allow`), or when
  `--permission-preset` names two different modes, mhc says so and stops with exit code 2.
- When it is not certain to be an exception, the deny stays. That is so for every deny of a path, as one
  file has many spellings: after `--permission read:secret=deny`, `--permission read:./secret=allow` does
  not open the file.

A preset does not lift a `--permission` rule, wherever it stands. To make an exception to the deny of a
path, write both rules in one value, separated by a comma.

## Session MCP servers

`--mcp-config <file>` attaches MCP servers to one run without touching any settings file. The file
is JSON of the form `{"mcpServers": {"<name>": {...}}}`, and each entry uses the same schema as an
entry in `~/.omo/agent/mcp.json` (see [configuration.md](configuration.md#locations)): `command`,
`args` and `env` for a stdio server, or `url`, `headers`, `bearerTokenEnv` and `auth` for a remote
one.

```json
{
  "mcpServers": {
    "docs": { "url": "https://mcp.example.com/mcp", "bearerTokenEnv": "DOCS_MCP_TOKEN" },
    "local": { "command": "my-mcp-server", "args": ["--stdio"] }
  }
}
```

The flag takes a single file path: inline JSON is not accepted, so a token kept in the file never
shows up in the process list, and if the flag is repeated only the last value is used. A relative
path is resolved from the directory mhc was started in. The servers are held in memory for that
process only: mhc never writes them to `mcp.json` or any other file, and it re-attaches them
whenever the session restarts in the same process (`/new`, resume, fork, session switch). `${VAR}`,
`${VAR:-default}` and `bearerTokenEnv` are read from the environment of the mhc process; an `env`
or `headers` value starting with `!` (a command to run) is rejected. For that session a server from the flag
replaces a same-named server from any other source (global, project, Claude Code or extension
config), and a diagnostic names the source it replaced.

A file that is missing, unreadable, not valid JSON or without an `mcpServers` object is reported
as an error (on stderr and, with `--mode rpc`, on the RPC stream) in a message that starts with
`--mcp-config <path>:`; a value that names no file or cannot be resolved may be a pasted secret,
so its message starts with `--mcp-config <value omitted>:` instead. The session still starts and
every other MCP server still loads; only the servers from the flag are absent. A single invalid
server entry (a schema error, or an `env`/`headers` value starting with `!`) costs only that
server: it is reported on the same channels as
`--mcp-config <path>: skipped MCP server '<name>': <reason>`, the reason never quotes the rejected
value, and the file's other servers still attach.
Servers from the flag are trusted like the global `mcp.json`, not gated by project trust, and a
stdio entry runs its command with the caller's trust, so only pass files you control.

## Interactive slash commands

Built in (`crates/maho-core/src/slash_commands.rs`): `/settings`, `/model`, `/thinking`,
`/scoped-models`, `/favorite-models`, `/tree`, `/fork`, `/clone`, `/new`, `/resume`, `/session`,
`/rename` (`/name`), `/export`, `/import`, `/share`, `/copy`, `/compact`, `/login`, `/logout`,
`/trust`, `/reload`, `/hotkeys`, `/changelog`, `/quit` (`/exit`). Extensions, skills
(`/skill:<name>` or `/<name>`) and prompt templates add more; type `/` in the editor to list them.
`/hotkeys` shows the keybindings, which can be overridden in `keybindings.json` in the agent
directory.
