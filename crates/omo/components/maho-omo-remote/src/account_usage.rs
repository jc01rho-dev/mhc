//! Port of `packages/omo-native/account-usage.ts`: the `omo account` help text and the pure
//! `accountHelp` matcher behind `omo account --help` / `-h` (#17043, upstream `1e730e7287`).
//!
//! Help is answered before any store, stdin, sync-pin, device-service or network access. The
//! matcher is deliberately pure (no dependencies, no I/O) so `run_account_verb` can call it before
//! dispatching to a verb.
//!
//! The fork has no `mhc account sign-in` verb: mhc signs a device in locally with `mhc login`
//! (`account.rs`), and `run_account_verb` has no `sign-in` arm. The upstream `sign-in` usage entry
//! is therefore intentionally absent; `mhc account sign-in --help` stays on the unknown-verb
//! invalid arm, and the upstream sign-in help/flag matrix cases are not ported.

/// `usage: omo account <command> [options]`, the head of every help answer.
pub const USAGE_HEAD: &str = "usage: omo account <command> [options]";

struct UsageEntry {
    /// The verbs this entry documents. The `"devices revoke"` subcommand carries a space in its
    /// first verb, which keeps it out of the top-level overview.
    verbs: &'static [&'static str],
    text: &'static str,
}

/// Every help entry the fork's `mhc account` verbs answer. The devices entry spans two lines (list
/// and revoke); the standalone `devices revoke` entry answers `devices revoke --help`.
const ENTRIES: &[UsageEntry] = &[
    UsageEntry {
        verbs: &["show"],
        text: "  show [--account <id>]                    print this machine's sign-in and sync state as JSON (never prints tokens)",
    },
    UsageEntry {
        verbs: &["adopt"],
        text: "  adopt [--replace]                        read a credential JSON from stdin and save it to this machine's store",
    },
    UsageEntry {
        verbs: &["token"],
        text: "  token                                    print the current access token as JSON (refreshes when expired; sensitive)",
    },
    UsageEntry {
        verbs: &["export"],
        text: "  export                                   print the stored credential JSON on stdout (contains tokens and keys; sensitive)",
    },
    UsageEntry {
        verbs: &["forget"],
        text: "  forget [--device <id>]                   remove this machine's stored sign-in and retire its sync pin",
    },
    UsageEntry {
        verbs: &["devices"],
        text: "  devices                                  list live devices on this account as JSON\n  devices revoke <id>                      sign out another device on this account by id, name, or unique prefix",
    },
    UsageEntry {
        verbs: &["devices revoke"],
        text: "  devices revoke <id>                      sign out another device on this account by id, name, or unique prefix",
    },
    UsageEntry {
        verbs: &["retire-sync"],
        text: "  retire-sync --account <id>               retire this machine's memory-sync pin for an account",
    },
    UsageEntry {
        verbs: &["store"],
        text: "  store status|enable|disable [--discard]  inspect or switch OmO's dedicated keychain store (macOS)",
    },
];

/// Top-level verbs that have help entries. Mirrors upstream's `OVERVIEW_ENTRIES` flat-mapped verbs:
/// the `"devices revoke"` subcommand entry is filtered out (its first verb contains a space). The
/// fork has no `sign-in` verb, so it is absent here too.
const KNOWN_VERBS: &[&str] = &[
    "show",
    "adopt",
    "token",
    "export",
    "forget",
    "devices",
    "retire-sync",
    "store",
];

fn is_help_flag(arg: Option<&str>) -> bool {
    matches!(arg, Some("--help") | Some("-h"))
}

/// The overview entries: every entry whose first verb has no space (excludes `devices revoke`).
fn overview_entries() -> impl Iterator<Item = &'static UsageEntry> {
    ENTRIES.iter().filter(|entry| !entry.verbs[0].contains(' '))
}

/// The full overview printed by top-level `--help` / `-h`: the usage head followed by every
/// overview entry's text, joined with newlines.
fn overview_text() -> String {
    let mut text = USAGE_HEAD.to_owned();
    for entry in overview_entries() {
        text.push('\n');
        text.push_str(entry.text);
    }
    text
}

/// The help text for one verb (and, for `devices revoke`, its subcommand). Falls back to the
/// overview for an unknown verb, matching upstream's `verbUsage`.
fn verb_usage(verb: &str, subverb: Option<&str>) -> String {
    if verb == "devices"
        && subverb == Some("revoke")
        && let Some(revoke) = ENTRIES
            .iter()
            .find(|entry| entry.verbs.contains(&"devices revoke"))
    {
        return format!("{USAGE_HEAD}\n{}", revoke.text);
    }
    if let Some(entry) = overview_entries().find(|entry| entry.verbs.contains(&verb)) {
        format!("{USAGE_HEAD}\n{}", entry.text)
    } else {
        overview_text()
    }
}

/// Answer `--help` / `-h` for `mhc account` and every known subcommand before any store, stdin or
/// network access. Returns `None` when `args` is not a help request: empty args, a leading argument
/// that is not a help flag for a known verb, or a help flag only after the `--` terminator. An
/// unknown verb (e.g. `unknown-verb --help`) returns `None` so the caller keeps it invalid.
pub fn account_help(args: &[String]) -> Option<String> {
    let first = args.first()?;
    if is_help_flag(Some(first.as_str())) {
        return Some(overview_text());
    }
    if !KNOWN_VERBS.contains(&first.as_str()) {
        return None;
    }
    let rest = args.get(1..).unwrap_or(&[]);
    // Everything after a literal `--` is positional, never an option: `export -- --help` is not help.
    let terminator = rest.iter().position(|arg| arg == "--");
    let options = match terminator {
        Some(index) => &rest[..index],
        None => rest,
    };
    if !options.iter().any(|arg| is_help_flag(Some(arg.as_str()))) {
        return None;
    }
    Some(verb_usage(
        first.as_str(),
        // The subcommand, when present, is the token immediately after the verb (e.g.
        // `devices revoke`); help flags and other options must not be mistaken for it.
        args.get(1).map(String::as_str),
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn argv(parts: &[&str]) -> Vec<String> {
        parts.iter().map(|part| (*part).to_owned()).collect()
    }

    #[test]
    fn empty_args_are_not_a_help_request() {
        assert!(account_help(&[]).is_none());
    }

    #[test]
    fn an_unknown_verb_keeps_help_invalid() {
        // `unknown-verb --help` is not answered: help is only for known verbs, so the caller keeps
        // it on the invalid default arm (upstream unknownFlagsMatrix tail).
        assert!(account_help(&argv(&["frobnicate", "--help"])).is_none());
        assert!(account_help(&argv(&["frobnicate", "-h"])).is_none());
    }

    #[test]
    fn the_terminator_stops_help_detection() {
        // `export -- --help`: the `--help` after a literal `--` is positional, not an option, so it
        // is not help and export's no-flags validation fails it closed.
        assert!(account_help(&argv(&["export", "--", "--help"])).is_none());
        // A help flag before the terminator is still answered; what follows is positional.
        let help = account_help(&argv(&["export", "--help", "--", "positional"]))
            .expect("help before the terminator is answered");
        assert!(help.contains(USAGE_HEAD));
        assert!(help.contains("export"));
    }

    #[test]
    fn top_level_and_every_known_verb_answer_help() {
        assert!(
            account_help(&argv(&["--help"]))
                .expect("top-level --help")
                .contains(USAGE_HEAD)
        );
        assert!(
            account_help(&argv(&["-h"]))
                .expect("top-level -h")
                .contains(USAGE_HEAD)
        );

        for &verb in KNOWN_VERBS {
            let text =
                account_help(&argv(&[verb, "--help"])).expect("every overview verb answers --help");
            assert!(text.contains(USAGE_HEAD), "{verb}: {text}");
        }

        let revoke =
            account_help(&argv(&["devices", "revoke", "--help"])).expect("devices revoke --help");
        assert!(revoke.contains("devices revoke"));
    }
}
