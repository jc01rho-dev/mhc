# omo v5.1.188 github-cli-reminder: SDK guidance per gh call (issue #592)

Source: oh-my-openagent `v5.1.188` (`c51872786e`), `packages/omo-senpi/src/components/github-cli-reminder/`.
The component port lands the final state of `7bd303d8ab`, `40dfac890b`, `0b6e083f80`, `d228bb8057`
and `b6e13a48fe`.

| omo commit | verdict |
|---|---|
| `7bd303d8ab` make gh reminders name the github SDK operation | ported (`detect.rs` `github_sdk_operation`, `github_sdk_guidance_data`) |
| `40dfac890b` correct gh reminder guidance details | ported (import line beside `SKILL.md`, one invocation walker) |
| `0b6e083f80` make the gh reminder insist, name the SDK call, and repeat | ported (dynamic reminder per call, no once-per-run slot, `codemode-` inner results skipped) |
| `d228bb8057` keep the mapping and walker module-private | ported (private helpers in `detect.rs`) |
| `b6e13a48fe` skip gh commands the skill leaves to gh | ported (`gh_only` commands/subcommands, deliberate token identity) |

The fork already ships the `github` skill at `assets/omo-latest/skills/github/`, including
`scripts/sdk.ts`, so the reminder's import path points at a file this repository provides.

The reminder text itself is dynamic now (it names the command, the typed SDK call and the resolved
skill import path), so it is built in `index.rs` (`build_reminder`) and not exported as a constant.
Tests assert the machine-consumed values (SDK operation, import path, command) and the absence of
typed guidance for general-only groups; they do not pin the prose wording.

Nothing in this change was compiled or tested locally; CI compiles and runs the crate's tests.
