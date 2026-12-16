//! The public command words of this build: the phrases the `Commands:` section of `help.txt`
//! lists. A request for help on one of them belongs to that command's own handler, never to the
//! top-level help (upstream mhc 8f1d2a2cf, cli-surface.md section 1). Commands the other build
//! profile serves are left out, so asking for them still prints the top-level help.

/// Each entry is a command phrase exactly as printed in help; multi-word phrases are space-separated.
#[cfg(feature = "omo")]
pub const COMMAND_WORDS: &[&str] = &[
    "install",
    "remove",
    "uninstall",
    "update",
    "list",
    "config",
    "host",
    "auth",
    "doctor",
    "session-of-pid",
    "import-omo",
    "mcp",
    "ulw-loop",
    "schedule",
    "models discover",
    "senpi-install",
    "remote",
    "sync",
    "account",
    "login",
    "whoami",
    "logout",
];

/// Each entry is a command phrase exactly as printed in help; multi-word phrases are space-separated.
#[cfg(not(feature = "omo"))]
pub const COMMAND_WORDS: &[&str] = &[
    "install",
    "remove",
    "uninstall",
    "update",
    "list",
    "config",
    "host",
    "auth",
    "doctor",
    "session-of-pid",
    "import-omo",
    "mcp",
    "schedule",
    "models discover",
    "gateway",
    "usage",
    "home",
    "setup",
    "init-deep",
];

/// The listed phrase `argv` starts with, if any.
pub fn leading_command_phrase(argv: &[String]) -> Option<&'static str> {
    COMMAND_WORDS.iter().copied().find(|phrase| {
        let words: Vec<&str> = phrase.split(' ').collect();
        argv.len() >= words.len()
            && words
                .iter()
                .zip(argv)
                .all(|(word, arg)| *word == arg.as_str())
    })
}

#[cfg(test)]
mod tests {
    use super::{COMMAND_WORDS, leading_command_phrase};

    fn argv(words: &[&str]) -> Vec<String> {
        words.iter().map(|word| (*word).to_owned()).collect()
    }

    #[test]
    fn a_listed_word_or_phrase_at_the_front_is_recognised() {
        // Given argv starting with a one-word command, a two-word phrase, and a chat message.
        // When looking up the leading phrase.
        // Then only the listed phrases match, and a lone first word of a phrase does not.
        assert_eq!(
            leading_command_phrase(&argv(&["doctor", "--help"])),
            Some("doctor")
        );
        assert_eq!(
            leading_command_phrase(&argv(&["models", "discover", "-h"])),
            Some("models discover")
        );
        assert_eq!(leading_command_phrase(&argv(&["models", "--help"])), None);
        assert_eq!(
            leading_command_phrase(&argv(&["no-such-command", "--help"])),
            None
        );
        assert_eq!(leading_command_phrase(&argv(&["--help", "doctor"])), None);
    }

    #[test]
    fn every_command_word_is_listed_in_help() {
        // Given the help text the root `--help` prints.
        let help = include_str!("help.txt");
        // Then each command word of this build appears there as `mhc <phrase>` or as one of the
        // `|`-separated alternatives of a shared line (`mhc login | whoami | logout`).
        for phrase in COMMAND_WORDS {
            assert!(
                help.contains(&format!("mhc {phrase}")) || help.contains(&format!("| {phrase}")),
                "{phrase} is not listed in help.txt"
            );
        }
    }
}
