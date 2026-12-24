//! Port of omo-senpi `components/github-cli-reminder/detect.ts` at omo
//! `c51872786ef640cf78891a02993d959c366bd72d` (v5.1.188): which tool call runs the `gh`
//! executable itself and the typed github SDK call that replaces it.
//!
//! The shell parsing is the claim-receipt crate's ([`shell_segments`] and [`cell_command_lines`]),
//! exactly as upstream imports `shellSegments` and `cellCommandLines` from that component, so a
//! mention of `gh` inside an argument, a commit message or a grep pattern never counts.

use std::sync::LazyLock;

use maho_ext_api::JsonValue;
use maho_omo_claim_receipt::{cell_command_lines, shell_segments};
use regex::Regex;

const MAX_DEPTH: usize = 3;

static ASSIGNMENT: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[A-Za-z_][A-Za-z0-9_]*=").expect("valid env-assignment regex"));

/// A line that runs the github skill's own scripts (its CLI, SDK or MCP) is the skill at work, not
/// a gh habit.
static GITHUB_SKILL_PATH: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?:^|[\\/])skills[\\/]github[\\/]").expect("valid skill path regex")
});

/// `bash -lc '<script>'`: the script is the argument after a flag whose letters end in `c`.
static SHELL_COMMAND_FLAG: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^-[a-z]*c$").expect("valid shell flag regex"));

/// The sentinel replacement for a gh group without a mapped verb: the reminder still names the
/// command but offers no typed call to replace it with.
pub const GENERAL_GUIDANCE: &str = "__github_sdk_general__";

/// Upstream `githubSdkGuidanceData`: the command the reminder names and the typed github SDK call
/// that replaces it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GithubSdkGuidanceData {
    pub command: String,
    pub replacements: Vec<String>,
}

fn is_shell_tool(tool_name: &str) -> bool {
    matches!(tool_name, "bash" | "powershell")
}

fn is_shell_keyword(word: &str) -> bool {
    matches!(
        word,
        "do" | "then" | "else" | "elif" | "if" | "while" | "until" | "!" | "{" | "}"
    )
}

fn is_wrapper(exe: &str) -> bool {
    matches!(
        exe,
        "env" | "time" | "nohup" | "command" | "exec" | "sudo" | "nice" | "timeout"
    )
}

fn is_shell(exe: &str) -> bool {
    matches!(exe, "bash" | "sh" | "zsh")
}

fn is_gh_only_command(command: &str) -> bool {
    matches!(
        command,
        "alias" | "completion" | "config" | "extension" | "skill" | "copilot" | "agent-task"
    )
}

fn is_gh_only_subcommand(command: &str, subcommand: &str) -> bool {
    matches!(
        (command, subcommand),
        ("auth", "login")
            | ("auth", "logout")
            | ("auth", "refresh")
            | ("auth", "switch")
            | ("auth", "setup-git")
            | ("auth", "token")
            | ("repo", "set-default")
            | ("codespace", "ssh")
            | ("codespace", "cp")
            | ("codespace", "code")
            | ("codespace", "jupyter")
            | ("codespace", "ports")
            | ("codespace", "logs")
            | ("codespace", "rebuild")
            | ("attestation", "verify")
            | ("release", "verify")
            | ("release", "verify-asset")
    )
}

fn is_general_sdk_group(group: &str) -> bool {
    matches!(
        group,
        "pr" | "issue"
            | "run"
            | "workflow"
            | "release"
            | "repo"
            | "search"
            | "api"
            | "label"
            | "secret"
            | "variable"
    )
}

fn github_sdk_operation(key: &str) -> Option<&'static str> {
    Some(match key {
        "pr view" => "client.pr.view({ repo, number })",
        "pr checks" => "client.pr.checks({ repo, number })",
        "pr list" => "client.pr.list({ repo })",
        "pr create" => "client.pr.create({ repo, title, head })",
        "pr merge" => "client.pr.merge({ repo, number, matchHeadSha })",
        "pr comment" => "client.pr.comment({ repo, number, body })",
        "pr edit" => "client.pr.edit({ repo, number })",
        "pr ready" => "client.pr.ready({ repo, number })",
        "pr diff" => "client.pr.diff({ repo, number })",
        "pr close" => "client.pr.close({ repo, number })",
        "pr review" => "client.pr.review({ repo, number, event })",
        "issue view" => "client.issue.view({ repo, number })",
        "issue list" => "client.issue.list({ repo })",
        "issue create" => "client.issue.create({ repo, title })",
        "issue comment" => "client.issue.comment({ repo, number, body })",
        "issue edit" => "client.issue.edit({ repo, number })",
        "issue close" => "client.issue.close({ repo, number })",
        "run view" => "client.run.view({ repo, id })",
        "run list" => "client.run.list({ repo })",
        "run rerun" => "client.run.rerun({ repo, id })",
        "run watch" => "client.run.wait({ repo, id })",
        "run cancel" => "client.run.cancel({ repo, id })",
        "run download" => "client.run.download({ repo, id })",
        "workflow run" => "client.run.dispatch({ repo, workflow })",
        "release view" => "client.release.view({ repo, tag })",
        "release list" => "client.release.list({ repo })",
        "release create" => "client.release.create({ repo, tag })",
        "repo view" => "client.repo.view({ repo })",
        "repo clone" => "client.repo.clone({ repo, dir })",
        "search issues" => "client.search.issues({ repo, query, type: \"issue\" })",
        "search prs" => "client.search.issues({ repo, query, type: \"pr\" })",
        "search code" => "client.search.code({ repo, query })",
        "api" => "client.api.rest({ path })",
        "api graphql" => "client.api.graphql({ query, variables })",
        "label list" => "client.label.list({ repo })",
        "label create" => "client.label.create({ repo, name })",
        "secret set" => "client.secret.set({ repo, name, value })",
        "variable set" => "client.variable.set({ repo, name, value })",
        _ => return None,
    })
}

/// Upstream `basename`: everything after the last `/` or `\`.
fn basename(path: &str) -> &str {
    let slash = path.rfind('/');
    let backslash = path.rfind('\\');
    match (slash, backslash) {
        (None, None) => path,
        (Some(slash), None) => &path[slash + 1..],
        (None, Some(backslash)) => &path[backslash + 1..],
        (Some(slash), Some(backslash)) => &path[slash.max(backslash) + 1..],
    }
}

/// `timeout 30 gh ...` carries a duration after its flags; the other wrappers go straight to the
/// command.
fn skip_wrapper<'a>(exe: &str, argv: &'a [String]) -> &'a [String] {
    let mut rest = &argv[1..];
    while let Some((first, tail)) = rest.split_first()
        && first.starts_with('-')
    {
        rest = tail;
    }
    if exe == "timeout" && !rest.is_empty() {
        &rest[1..]
    } else {
        rest
    }
}

/// The gh and `gh api` flags whose value is the next token. The attached forms (`-XPOST`,
/// `--repo=o/r`) are one token and need no entry.
fn takes_value(flag: &str) -> bool {
    matches!(
        flag,
        "-R" | "--repo"
            | "--hostname"
            | "-X"
            | "--method"
            | "-f"
            | "--raw-field"
            | "-F"
            | "--field"
            | "-H"
            | "--header"
            | "-q"
            | "--jq"
            | "-t"
            | "--template"
            | "--input"
            | "--cache"
            | "-p"
            | "--preview"
    )
}

/// The words after `gh` that name the command: flags and the values they consume are skipped.
/// Upstream skips the flags only, so `gh api -X POST graphql` reads as `api POST` there.
fn command_words(args: &[String]) -> impl Iterator<Item = &str> {
    let mut is_value = false;
    args.iter().map(String::as_str).filter(move |arg| {
        if std::mem::take(&mut is_value) {
            return false;
        }
        if arg.starts_with('-') {
            is_value = takes_value(arg);
            return false;
        }
        true
    })
}

/// Upstream `ghOnly`: the first two command words after `gh`.
fn gh_only(args: &[String]) -> bool {
    let mut words = command_words(args);
    let Some(command) = words.next() else {
        return false;
    };
    let subcommand = words.next().unwrap_or("");
    is_gh_only_command(command) || is_gh_only_subcommand(command, subcommand)
}

/// Upstream `ghInvocationsInArgv`: the arguments of every `gh` invocation in one shell segment.
///
/// A deliberate token assignment (`GH_TOKEN=... gh ...`) hands a token to the skill's own SDK and
/// never counts; the gh commands the github skill leaves to gh are skipped too.
fn gh_invocations_in_argv(argv: &[String], depth: usize) -> Vec<Vec<String>> {
    let mut rest = argv;
    let mut deliberate_identity = false;
    while let Some((word, tail)) = rest.split_first() {
        if ASSIGNMENT.is_match(word) {
            deliberate_identity |=
                word.starts_with("GH_TOKEN=") || word.starts_with("GITHUB_TOKEN=");
            rest = tail;
            continue;
        }
        if is_shell_keyword(word) {
            rest = tail;
            continue;
        }
        let exe = basename(word);
        if is_wrapper(exe) {
            rest = skip_wrapper(exe, rest);
            continue;
        }
        if is_shell(exe) {
            let flag = rest
                .iter()
                .enumerate()
                .find(|(index, arg)| *index > 0 && SHELL_COMMAND_FLAG.is_match(arg));
            let Some(script) = flag.and_then(|(index, _)| rest.get(index + 1)) else {
                return Vec::new();
            };
            if deliberate_identity || depth >= MAX_DEPTH {
                return Vec::new();
            }
            return gh_invocations_in_line(script, depth + 1);
        }
        if exe != "gh" && exe != "gh.exe" {
            return Vec::new();
        }
        let args = &rest[1..];
        return if deliberate_identity || gh_only(args) {
            Vec::new()
        } else {
            vec![args.to_vec()]
        };
    }
    Vec::new()
}

fn gh_invocations_in_line(line: &str, depth: usize) -> Vec<Vec<String>> {
    if GITHUB_SKILL_PATH.is_match(line) {
        return Vec::new();
    }
    shell_segments(line)
        .iter()
        .flat_map(|argv| gh_invocations_in_argv(argv, depth))
        .collect()
}

fn tool_call_lines(tool_name: &str, input: &JsonValue) -> Vec<String> {
    if is_shell_tool(tool_name) {
        return input
            .get("command")
            .and_then(JsonValue::as_str)
            .map(|command| vec![command.to_owned()])
            .unwrap_or_default();
    }
    if tool_name == "eval"
        && let Some(code) = input.get("code").and_then(JsonValue::as_str)
    {
        return cell_command_lines(code)
            .into_iter()
            .flat_map(|entry| entry.lines)
            .collect();
    }
    Vec::new()
}

fn tool_call_gh_invocations(tool_name: &str, input: &JsonValue) -> Vec<Vec<String>> {
    tool_call_lines(tool_name, input)
        .iter()
        .flat_map(|line| gh_invocations_in_line(line, 0))
        .collect()
}

/// Whether a shell command line runs the `gh` executable itself in any segment; a mention of `gh`
/// never counts.
#[must_use]
pub fn line_runs_gh(line: &str) -> bool {
    !gh_invocations_in_line(line, 0).is_empty()
}

/// Whether a bash/powershell command or an eval cell's shell strings ran `gh`.
#[must_use]
pub fn tool_call_runs_gh(tool_name: &str, input: &JsonValue) -> bool {
    !tool_call_gh_invocations(tool_name, input).is_empty()
}

/// One `gh` invocation's command and the typed SDK call that replaces it. A group without a mapped
/// verb still gets guidance if the group has an SDK surface, with [`GENERAL_GUIDANCE`] standing in
/// for the operation.
fn invocation_guidance(args: &[String]) -> Option<GithubSdkGuidanceData> {
    let words: Vec<&str> = command_words(args).take(2).collect();
    let group = words.first().copied().unwrap_or("");
    let key = words.join(" ");
    if let Some(operation) = github_sdk_operation(&key) {
        return Some(GithubSdkGuidanceData {
            command: key,
            replacements: vec![operation.to_owned()],
        });
    }
    if group == "api" {
        return Some(GithubSdkGuidanceData {
            command: group.to_owned(),
            replacements: vec![
                github_sdk_operation("api")
                    .expect("api operation is mapped")
                    .to_owned(),
            ],
        });
    }
    is_general_sdk_group(group).then(|| GithubSdkGuidanceData {
        command: group.to_owned(),
        replacements: vec![GENERAL_GUIDANCE.to_owned()],
    })
}

/// Upstream `githubSdkGuidanceData`, over every `gh` invocation of the call: the first one with a
/// typed SDK call, else the first with general guidance. Upstream reads the first invocation only,
/// so `gh auth status && gh pr view 1` gets nothing there.
#[must_use]
pub fn github_sdk_guidance_data(
    tool_name: &str,
    input: &JsonValue,
) -> Option<GithubSdkGuidanceData> {
    let guidance: Vec<GithubSdkGuidanceData> = tool_call_gh_invocations(tool_name, input)
        .iter()
        .filter_map(|args| invocation_guidance(args))
        .collect();
    guidance
        .iter()
        .find(|data| data.replacements != [GENERAL_GUIDANCE])
        .or_else(|| guidance.first())
        .cloned()
}
