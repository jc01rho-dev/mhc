//! Port of senpi packages/coding-agent/src/core/share/share-redaction-flags.ts.
//!
//! Secrets passed on a command line, redacted from text that leaves the machine: a long flag whose
//! name is sensitive (`--password x`, `--token=x`, `--api-key "a b"`, also across a line
//! continuation and after `=` with any number of continuations), a known client's short flag
//! (`mysql -p...`, `sshpass -p x` across sshpass's own options only, `redis-cli -a x`,
//! `docker login -p x`), also across line continuations, `curl -u user:pw` (clustered `-su`,
//! `--user=`; only the password half; the user of a quoted credential stays), a
//! `PGPASSWORD=`-style assignment, a sensitive flag's value and a client's password in an argument
//! list, and a secret stated in prose when the value looks like one.

use std::sync::OnceLock;

use fancy_regex::{Captures, Regex};
use serde_json::Value;

use super::share_redaction::{
    ShareRedactionCategory, ShareRedactionTally, count, group, replace_all,
};
use super::share_sensitive_key::is_sensitive_key_name;

const REDACTED: &str = "<redacted>";
/// A line continuation: a backslash and a newline, as the shell reads it.
const CONT: &str = r"\\(?:\r\n|\n)";
/// Whitespace as the shell reads a command: a line continuation is part of it.
const CMD_SEP: &str = r"(?:[ \t]|\\(?:\r\n|\n))+";
/// The rest of one command: crosses a line continuation, never a newline or `;`, `&`, `|`.
const SAME_COMMAND: &str = r"(?:\\(?:\r\n|\n)|[^;&|\n])*?";
/// sshpass's own options come before the command it runs (`sshpass -e ssh -p 2222 host`): its
/// `-p` rule must not reach past them into that command.
const SSHPASS_OPTIONS: &str =
    r"(?:(?:[ \t]|\\(?:\r\n|\n))+(?:-[ev]|-[fdP](?:(?:[ \t]|\\(?:\r\n|\n))+)?[^\s-][^\s]*))*";
/// A value: double-quoted, single-quoted or bare. Always the last three groups of a pattern. A bare
/// value may start with an escaped character (`\$hunter2`), never with a line continuation.
const VALUE: &str = r#"(?:"((?:[^"\\\n]|\\.)*)"|'([^'\n]*)'|((?:\\[^\r\n]|[^\s"'\\])[^\s"']*))"#;
/// curl's short flags that take no value: only these can come before `u` in a cluster (`-sSu`). After
/// any other letter the rest is that flag's value (`-durl=https://x`).
const CURL_SWITCHES: &str = "012346aBfgGiIjJklLMnNOpqRsSvVZ#";

struct Flags {
    /// `--password x`, `--token=x`, across a continuation or after `=` with any number of
    /// continuations: name, separator, then [`VALUE`].
    long: Regex,
    /// A known client's short flag: the prefix that stays, then [`VALUE`]. `sshpass -p` only
    /// crosses sshpass's own options, never the command it runs.
    client: Regex,
    /// `PGPASSWORD=x`: the assignment that stays, then [`VALUE`].
    env: Regex,
    /// `curl -u user:pw`, `--user=user:pw`, `-uuser:pw`, clustered `-su`, quoted or not, across a
    /// continuation: the prefix with the user, then the quote, the quoted user and password, the
    /// bare user and password.
    curl_user: Regex,
    /// `password is hunter2x`: the words that stay, then [`VALUE`].
    prose: Regex,
    /// Boolean switches whose names read as sensitive take no value (`pg_dump --no-password db`).
    boolean_switch: Regex,
    /// Suffixes marking a flag whose value comes from elsewhere (`--password-file`), not a secret.
    from_elsewhere: Regex,
    /// Clients whose bare `--password` only asks for a prompt: the word after it is the database.
    prompting_client: Regex,
    /// Words before a command's program that are not its program: `VAR=value`, `sudo`, `env`.
    not_program: Regex,
    /// After a number in prose: a length (`the password is 12 characters long`), not a secret.
    length_unit: Regex,
    /// A word, also hyphenated (`short-lived`): the sentence going on.
    prose_word: Regex,
}

fn flags() -> &'static Flags {
    static FLAGS: OnceLock<Flags> = OnceLock::new();
    FLAGS.get_or_init(|| {
        // Every pattern below is a constant of this module, so a build failure is a bug, not input.
        fn compile(pattern: &str) -> Regex {
            match Regex::new(pattern) {
                Ok(compiled) => compiled,
                Err(_) => unreachable!("share flag pattern is a constant that compiles"),
            }
        }
        Flags {
            long: compile(&format!(
                r#"(?i)--([A-Za-z][A-Za-z0-9_-]{{0,63}})(=(?:[ \t]*{CONT}[ \t]*)*|{CMD_SEP}){VALUE}"#
            )),
            // Only the command's own program counts for the prompt exception, and a flag may not
            // cross a command separator. `sshpass -p` and `docker login -p` also take the value
            // glued on (`-ppw`, `-p=pw`); only mysql's glued `-p` can be the start of `-password`.
            // A line continuation counts as whitespace here, and sshpass's `-p` never reaches
            // past sshpass's own options into the command it runs.
            client: compile(&format!(
                r"(\b(?:mysql|mysqldump|mysqladmin|mariadb|mariadb-dump)\b{SAME_COMMAND}{CMD_SEP}-p(?:{CONT})?(?!assword)|\bsshpass\b{SSHPASS_OPTIONS}{CMD_SEP}-p(?:{CMD_SEP})?|\bredis-cli\b{SAME_COMMAND}{CMD_SEP}-a{CMD_SEP}|\bdocker\b{SAME_COMMAND}{CMD_SEP}login\b{SAME_COMMAND}{CMD_SEP}-p(?:{CMD_SEP}|=)?){VALUE}"
            )),
            env: compile(&format!(
                r"\b((?:PGPASSWORD|MYSQL_PWD|REDISCLI_AUTH|SSHPASS)[ \t]*=[ \t]*){VALUE}"
            )),
            curl_user: compile(&format!(
                r#"(\bcurl\b{SAME_COMMAND}{CMD_SEP}(?:-[{CURL_SWITCHES}]*u|--user(?![\w-]))(?:=|{CMD_SEP})?)(?:(["'])([^:\n"'\\]*:)((?:(?!\2)[^\n])*)\2|((?:\\[^\r\n]|[^\s:"'\\])*:)((?:\\[^\r\n]|[^\s"'\\])[^\s"']*))"#
            )),
            prose: compile(&format!(
                r"(?i)\b((?:password|passphrase|passwd|secret|token)[ \t]+(?:is|was)(?:[ \t]*:[ \t]*|[ \t]+)){VALUE}"
            )),
            boolean_switch: compile(r"(?i)^(?:no|ask|skip)-"),
            from_elsewhere: compile(r"(?i)-(?:stdin|file|path|env|prompt|command|cmd)$"),
            prompting_client: compile(r"(?i)^(?:psql|mysql|mysqldump|mysqladmin|mariadb|mariadb-dump)$"),
            not_program: compile(r"^(?:[A-Za-z_][A-Za-z0-9_]*=.*|(?i:sudo)|(?i:env))$"),
            length_unit: compile(r"(?i)^[ \t]+(?:characters?|chars?|letters?|digits?|bytes?|long)\b"),
            prose_word: compile(r"^[A-Za-z]+(?:-[A-Za-z]+)*$"),
        }
    })
}

fn takes_no_value(name: &str) -> bool {
    let flags = flags();
    // A match that fails to run counts as a flag that takes a value, so its value is redacted.
    flags.boolean_switch.is_match(name).unwrap_or(false)
        || flags.from_elsewhere.is_match(name).unwrap_or(false)
}

/// senpi `proseLooksSecret`: a bare value in prose goes only when it looks like a secret (a digit
/// or a symbol in it). A word, also a hyphenated one (`short-lived`), and a length stay. `next` is the
/// text after the value.
fn prose_looks_secret(value: &str, next: &str) -> bool {
    let flags = flags();
    if !value.is_empty()
        && value.bytes().all(|b| b.is_ascii_digit())
        && flags.length_unit.is_match(next).unwrap_or(false)
    {
        return false;
    }
    // A match that fails to run counts as secret-looking, so the value is redacted.
    !flags.prose_word.is_match(value).unwrap_or(false)
}

/// Whether the program of the command these words start (its first word past env assignments,
/// `sudo` and `env`, by its file name) is a client whose `--password` prompts.
fn program_prompts_for_password(words: &[&str]) -> bool {
    let flags = flags();
    words
        .iter()
        .find(|word| !flags.not_program.is_match(word).unwrap_or(false))
        .map(|program| program.rsplit(['/', '\\']).next().unwrap_or(program))
        .is_some_and(|program| flags.prompting_client.is_match(program).unwrap_or(false))
}

/// Whether `--password` at `offset` in `text` only asks the client for a prompt.
fn prompts_for_password(text: &str, offset: usize, flag: &str, separator: &str) -> bool {
    if separator.starts_with('=') || !flag.eq_ignore_ascii_case("--password") {
        return false;
    }
    let before = &text[..offset];
    // Past the last byte of the nearest separator: `;`, `&` (also the second byte of `&&`), `|`
    // (also of `||`) or a newline.
    let command_start = before.rfind([';', '&', '|', '\n']).map_or(0, |at| at + 1);
    let words: Vec<&str> = before[command_start..]
        .split([' ', '\t'])
        .filter(|word| !word.is_empty())
        .collect();
    program_prompts_for_password(&words)
}

/// The value of [`VALUE`] starting at group `first`, and the quote it was written in.
fn value_and_quote<'a>(caps: &'a Captures, first: usize) -> (&'a str, &'a str) {
    if let Some(found) = caps.get(first) {
        return (found.as_str(), "\"");
    }
    if let Some(found) = caps.get(first + 1) {
        return (found.as_str(), "'");
    }
    (caps.get(first + 2).map_or("", |found| found.as_str()), "")
}

fn already_redacted(value: &str) -> bool {
    value
        .trim()
        .trim_matches(['"', '\''])
        .trim()
        .starts_with(REDACTED)
}

/// Redacts every secret a command line passes as a flag, an assignment or a sentence.
pub fn redact_flag_secrets(text: &str, tally: &mut ShareRedactionTally) -> String {
    let flags = flags();
    let mut result = replace_all(&flags.env, text, |caps| {
        let (value, quote) = value_and_quote(caps, 2);
        if already_redacted(value) {
            return group(caps, 0).to_owned();
        }
        count(tally, ShareRedactionCategory::Credential);
        format!("{}{quote}{REDACTED}{quote}", group(caps, 1))
    });
    let scanned = result.clone();
    result = replace_all(&flags.long, &result, |caps| {
        let name = group(caps, 1);
        let separator = group(caps, 2);
        let (value, quote) = value_and_quote(caps, 3);
        let offset = caps.get(0).map_or(0, |found| found.start());
        if !is_sensitive_key_name(name)
            || takes_no_value(name)
            || prompts_for_password(&scanned, offset, &format!("--{name}"), separator)
            || already_redacted(value)
        {
            return group(caps, 0).to_owned();
        }
        count(tally, ShareRedactionCategory::Credential);
        format!("--{name}{separator}{quote}{REDACTED}{quote}")
    });
    result = replace_all(&flags.client, &result, |caps| {
        let (value, quote) = value_and_quote(caps, 2);
        if already_redacted(value) {
            return group(caps, 0).to_owned();
        }
        count(tally, ShareRedactionCategory::Credential);
        format!("{}{quote}{REDACTED}{quote}", group(caps, 1))
    });
    result = replace_all(&flags.curl_user, &result, |caps| {
        let quote = group(caps, 2);
        let (user, password) = if quote.is_empty() {
            (group(caps, 5), group(caps, 6))
        } else {
            (group(caps, 3), group(caps, 4))
        };
        if already_redacted(password) {
            return group(caps, 0).to_owned();
        }
        count(tally, ShareRedactionCategory::Credential);
        format!("{}{quote}{user}{REDACTED}{quote}", group(caps, 1))
    });
    replace_all(&flags.prose, &result, |caps| {
        let (value, quote) = value_and_quote(caps, 2);
        // Read, not matched: the next word may start the next secret (`... is expired password is x`).
        let next = caps.get(0).map_or("", |found| &result[found.end()..]);
        if (quote.is_empty() && !prose_looks_secret(value, next)) || already_redacted(value) {
            return group(caps, 0).to_owned();
        }
        count(tally, ShareRedactionCategory::Credential);
        format!("{}{quote}{REDACTED}{quote}", group(caps, 1))
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ArgvClient {
    Mysql,
    Sshpass,
    Redis,
    DockerLogin,
    Curl,
}

/// The client whose password flag the argument at `index` belongs to, by the words before it.
fn argv_client(items: &[Value], index: usize) -> Option<ArgvClient> {
    let words: Vec<&str> = items[..index].iter().filter_map(Value::as_str).collect();
    let programs: Vec<&str> = words
        .iter()
        .map(|word| word.rsplit(['/', '\\']).next().unwrap_or(*word))
        .collect();
    if programs.iter().any(|program| {
        matches!(
            *program,
            "mysql" | "mysqldump" | "mysqladmin" | "mariadb" | "mariadb-dump"
        )
    }) {
        return Some(ArgvClient::Mysql);
    }
    if programs.contains(&"redis-cli") {
        return Some(ArgvClient::Redis);
    }
    if programs.contains(&"curl") {
        return Some(ArgvClient::Curl);
    }
    if programs.contains(&"docker") && words.contains(&"login") {
        return Some(ArgvClient::DockerLogin);
    }
    let at = programs.iter().position(|program| *program == "sshpass")?;
    // Only sshpass's own options, before the command it runs, belong to it.
    let rest = &words[at + 1..];
    rest.iter()
        .enumerate()
        .all(|(at, word)| {
            word.starts_with('-')
                || at
                    .checked_sub(1)
                    .is_some_and(|before| matches!(rest[before], "-f" | "-d" | "-P"))
        })
        .then_some(ArgvClient::Sshpass)
}

fn is_curl_user_flag(word: &str) -> bool {
    word == "--user"
        || word.strip_prefix('-').is_some_and(|rest| {
            rest.strip_suffix('u')
                .is_some_and(|switches| switches.chars().all(|c| CURL_SWITCHES.contains(c)))
        })
}

/// The redacted form of `item` when it is a client's password value, else `None`. Only a value that is
/// already the whole placeholder is left alone: an earlier rule may have replaced just a part of it.
fn client_secret(client: Option<ArgvClient>, previous: Option<&str>, item: &str) -> Option<String> {
    match client? {
        ArgvClient::Mysql => item
            .strip_prefix("-p")
            .filter(|rest| !rest.is_empty() && *rest != REDACTED && !rest.starts_with("assword"))
            .map(|_| format!("-p{REDACTED}")),
        ArgvClient::Sshpass => {
            if let Some(rest) = item.strip_prefix("-p").filter(|rest| !rest.is_empty()) {
                return (rest != REDACTED).then(|| format!("-p{REDACTED}"));
            }
            if previous == Some("-p") {
                return Some(REDACTED.to_owned());
            }
            None
        }
        ArgvClient::Redis => {
            if previous == Some("-a") {
                Some(REDACTED.to_owned())
            } else {
                None
            }
        }
        ArgvClient::DockerLogin => {
            if previous == Some("-p") {
                return Some(REDACTED.to_owned());
            }
            // Glued: `-ppw`, `-p=pw`.
            let (flag, value) = match item.strip_prefix("-p=") {
                Some(value) => ("-p=", value),
                None => ("-p", item.strip_prefix("-p")?),
            };
            (!value.is_empty() && value != REDACTED).then(|| format!("{flag}{REDACTED}"))
        }
        ArgvClient::Curl => {
            // Glued: `-ualice:pw`, `-sualice:pw`, `--user=alice:pw`.
            let glued = item
                .strip_prefix("--user=")
                .map(|rest| ("--user=", rest))
                .or_else(|| {
                    let body = item.strip_prefix('-')?;
                    let at = body.find(|c: char| !CURL_SWITCHES.contains(c))?;
                    let rest = body[at..].strip_prefix('u')?;
                    Some((&item[..at + 2], rest))
                });
            if let Some((flag, rest)) = glued
                && let Some(colon) = rest.find(':').filter(|colon| *colon + 1 < rest.len())
            {
                return (rest[colon + 1..] != *REDACTED)
                    .then(|| format!("{flag}{}{REDACTED}", &rest[..=colon]));
            }
            let colon = item.find(':').filter(|colon| {
                *colon + 1 < item.len()
                    && item[*colon + 1..] != *REDACTED
                    && !item[..*colon].chars().any(char::is_whitespace)
            })?;
            previous
                .filter(|flag| is_curl_user_flag(flag))
                .map(|_| format!("{}{}", &item[..=colon], REDACTED))
        }
    }
}

/// Redacts the value after a sensitive flag in an argument list (`["psql", "--password", "db"]`),
/// or a known client's password value (`["mysql", "-ppw"]`, `["sshpass", "-p", "pw", ...]`),
/// keeping the database a prompting client would read as its prompt answer.
pub fn redact_flag_arguments(items: &[Value], tally: &mut ShareRedactionTally) -> Vec<Value> {
    let mut out = items.to_vec();
    for (index, item) in items.iter().enumerate() {
        let Some(text) = item
            .as_str()
            .filter(|text| !text.is_empty() && !already_redacted(text))
        else {
            continue;
        };
        let previous = index
            .checked_sub(1)
            .and_then(|before| items[before].as_str());
        if let Some(redacted) = client_secret(argv_client(items, index), previous, text) {
            count(tally, ShareRedactionCategory::Credential);
            out[index] = Value::String(redacted);
            continue;
        }
        if text.starts_with('-') {
            continue;
        }
        let Some(previous) = previous else {
            continue;
        };
        let Some(name) = previous.strip_prefix("--").filter(|name| {
            !name.is_empty()
                && name
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || c == '_' || c == '-')
        }) else {
            continue;
        };
        if !is_sensitive_key_name(name) || takes_no_value(name) {
            continue;
        }
        let words: Vec<&str> = items[..index].iter().filter_map(Value::as_str).collect();
        if name.eq_ignore_ascii_case("password") && program_prompts_for_password(&words) {
            continue;
        }
        count(tally, ShareRedactionCategory::Credential);
        out[index] = Value::String(REDACTED.to_owned());
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The redacted text, checked to be stable under a second pass (the preview may redact twice).
    fn redact(text: &str) -> String {
        let mut tally = ShareRedactionTally::new();
        let once = redact_flag_secrets(text, &mut tally);
        let mut second = ShareRedactionTally::new();
        let twice = redact_flag_secrets(&once, &mut second);
        assert_eq!(twice, once, "redaction is idempotent: {text}");
        assert!(second.is_empty(), "a second pass counts nothing: {text}");
        once
    }

    const PASSWORD: &str = "hunter2x";

    fn redact_args(args: &[&str]) -> Vec<String> {
        let items: Vec<Value> = args
            .iter()
            .map(|arg| Value::String((*arg).to_owned()))
            .collect();
        let mut tally = ShareRedactionTally::new();
        redact_flag_arguments(&items, &mut tally)
            .into_iter()
            .map(|item| item.as_str().unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn a_sensitive_flag_loses_its_value_in_every_spelling() {
        for command in [
            format!("tool --password {PASSWORD}"),
            format!("tool --token={PASSWORD}"),
            format!("tool --api-key \"{PASSWORD}\""),
            format!("tool --secret '{PASSWORD}'"),
            format!("tool --Password {PASSWORD}"),
            // Across a line continuation.
            format!("tool --password \\\n  {PASSWORD}"),
        ] {
            let redacted = redact(&command);
            assert!(!redacted.contains(PASSWORD), "{command} -> {redacted}");
        }
        assert_eq!(
            redact(&format!("tool --token={PASSWORD}")),
            "tool --token=<redacted>"
        );
    }

    #[test]
    fn an_ordinary_flag_keeps_its_value() {
        for command in [
            "tool --verbose out.log",
            "tool --path /tmp/x",
            "mkdir -p /tmp/x",
            "ssh -p 2222 host",
            // A user without a password is not a credential.
            "curl -u alice https://example.com",
            "curl --user-agent=Foo:bar https://x",
        ] {
            assert_eq!(redact(command), command);
        }
    }

    #[test]
    fn a_boolean_switch_or_a_value_from_elsewhere_takes_no_value() {
        for command in [
            "pg_dump --no-password mydb",
            "ansible-playbook --ask-pass site.yml",
            "ansible-playbook --ask-vault-pass site.yml",
            "tool --skip-password run",
            "tool --password-file /tmp/secret",
        ] {
            assert_eq!(redact(command), command);
        }
    }

    #[test]
    fn only_a_prompting_client_keeps_the_word_after_password() {
        for command in [
            "psql --password mydb",
            "mysql -u root --password mydb",
            "PGHOST=db sudo psql --password mydb",
            "/usr/bin/psql --password mydb",
        ] {
            assert_eq!(redact(command), command);
        }
        for command in [
            format!("./scripts/backup-mysql.sh --password {PASSWORD}"),
            format!("migrate --db-host mysql.internal --password {PASSWORD}"),
            format!("deploy --driver psql --password {PASSWORD}"),
            format!("psql -c x; deploy --password {PASSWORD}"),
            format!("psql -c x & deploy --password {PASSWORD}"),
        ] {
            let redacted = redact(&command);
            assert!(!redacted.contains(PASSWORD), "{command} -> {redacted}");
        }
    }

    /// The command after `&&` or `||` starts past the whole operator, so its program is read.
    #[test]
    fn a_prompting_client_after_a_two_byte_operator_keeps_its_database() {
        for command in [
            "echo ok && psql --password mydb",
            "false || psql --password mydb",
        ] {
            assert_eq!(redact(command), command);
        }
    }

    #[test]
    fn a_secret_assignment_flag_or_curl_password_is_redacted() {
        for command in [
            format!("PGPASSWORD={PASSWORD} psql -h db"),
            format!("MYSQL_PWD='{PASSWORD}' mysql"),
            format!("curl -u alice:{PASSWORD} https://x"),
            format!("curl --user alice:{PASSWORD} https://x"),
            format!("sshpass -p {PASSWORD} ssh host"),
            format!("redis-cli -a {PASSWORD} ping"),
            format!("docker login -p {PASSWORD} -u alice"),
            format!("mysql -u root -p{PASSWORD} db"),
        ] {
            let redacted = redact(&command);
            assert!(!redacted.contains(PASSWORD), "{command} -> {redacted}");
        }
        assert_eq!(
            redact(&format!("curl -u alice:{PASSWORD} https://x")),
            "curl -u alice:<redacted> https://x"
        );
    }

    /// `--user=`, a value glued to `sshpass -p` or `docker login -p`, and a value that happens to
    /// start with `assword` are redacted too.
    #[test]
    fn a_client_password_in_its_other_spellings_is_redacted() {
        for (command, expected) in [
            (
                format!("curl --user=alice:{PASSWORD} https://x"),
                "curl --user=alice:<redacted> https://x",
            ),
            (
                format!("sshpass -p{PASSWORD} ssh host"),
                "sshpass -p<redacted> ssh host",
            ),
            (
                format!("docker login -p={PASSWORD} -u alice"),
                "docker login -p=<redacted> -u alice",
            ),
            (
                format!("docker login -p{PASSWORD} -u alice"),
                "docker login -p<redacted> -u alice",
            ),
            (
                format!("sshpass -p assword{PASSWORD} ssh host"),
                "sshpass -p <redacted> ssh host",
            ),
            (
                format!("redis-cli -a assword{PASSWORD} ping"),
                "redis-cli -a <redacted> ping",
            ),
            (
                format!("docker login -p assword{PASSWORD}"),
                "docker login -p <redacted>",
            ),
        ] {
            assert_eq!(redact(&command), expected, "{command}");
        }
        // A prompting mysql `-p` and other programs' `-p` keep what follows.
        for command in [
            "mysql -u root -p db",
            "docker run -p 8080:80 img",
            "docker login --password-stdin",
        ] {
            assert_eq!(redact(command), command);
        }
    }

    /// A client's flag and its value may be split by a line continuation.
    #[test]
    fn a_client_password_across_a_line_continuation_is_redacted() {
        for (command, expected) in [
            (
                format!("mysql \\\n  -u root \\\n  -p{PASSWORD} db"),
                "mysql \\\n  -u root \\\n  -p<redacted> db",
            ),
            (
                format!("mysql -u root \\\n -p'{PASSWORD} x' db"),
                "mysql -u root \\\n -p'<redacted>' db",
            ),
            (
                format!("sshpass -p \\\n {PASSWORD} ssh host"),
                "sshpass -p \\\n <redacted> ssh host",
            ),
            (
                format!("curl \\\n -u alice:{PASSWORD} https://x"),
                "curl \\\n -u alice:<redacted> https://x",
            ),
        ] {
            assert_eq!(redact(&command), expected, "{command}");
        }
    }

    /// A quoted `curl` credential is one value, but only its password half goes.
    #[test]
    fn a_quoted_curl_credential_keeps_its_user() {
        let command = format!("curl -u 'alice:{PASSWORD} x y' https://x");
        let mut tally = ShareRedactionTally::new();
        let redacted = redact_flag_secrets(&command, &mut tally);
        assert_eq!(redacted, "curl -u 'alice:<redacted>' https://x");
        assert_eq!(tally.get(&ShareRedactionCategory::Credential), Some(&1));
    }

    /// A clustered curl flag, a continuation right after `=` or a double continuation, docker
    /// login, and sshpass's own options with `-p` still crossed are redacted.
    #[test]
    fn a_clustered_curl_flag_and_continued_equals_are_redacted() {
        assert_eq!(
            redact(&format!("curl -su alice:{PASSWORD} https://x")),
            "curl -su alice:<redacted> https://x"
        );
        assert_eq!(
            redact(&format!("curl -sSu alice:{PASSWORD} https://x")),
            "curl -sSu alice:<redacted> https://x"
        );
        assert_eq!(
            redact(&format!("tool --password=\\\n{PASSWORD}")),
            "tool --password=\\\n<redacted>"
        );
        for (command, expected) in [
            (
                format!("tool --password \\\n \\\n {PASSWORD}"),
                "tool --password \\\n \\\n <redacted>",
            ),
            (
                format!("docker login -u bob -p {PASSWORD} registry.example.com"),
                "docker login -u bob -p <redacted> registry.example.com",
            ),
            (
                format!("sshpass -v -p {PASSWORD} ssh host"),
                "sshpass -v -p <redacted> ssh host",
            ),
            (
                format!("sshpass -f pw -P assphrase -p {PASSWORD} ssh h"),
                "sshpass -f pw -P assphrase -p <redacted> ssh h",
            ),
        ] {
            assert_eq!(redact(&command), expected, "{command}");
        }
    }

    /// A shell-escaped first character is part of the secret, and so is a Windows domain's backslash
    /// part of curl's user.
    #[test]
    fn a_value_starting_with_an_escaped_character_is_redacted() {
        for (command, expected) in [
            (r"tool --password \$hunter2", "tool --password <redacted>"),
            (r"PGPASSWORD=\!hunter2 psql", "PGPASSWORD=<redacted> psql"),
            (
                r"sshpass -p \$hunter2 ssh host",
                "sshpass -p <redacted> ssh host",
            ),
            (
                r"curl -u alice:\!hunter2 https://x",
                "curl -u alice:<redacted> https://x",
            ),
            (
                r"curl -u corp\\alice:hunter2 https://x",
                r"curl -u corp\\alice:<redacted> https://x",
            ),
            (
                "tool --password \\\n \\$hunter2",
                "tool --password \\\n <redacted>",
            ),
        ] {
            assert_eq!(redact(command), expected, "{command}");
        }
    }

    /// Another curl flag's glued value may hold a `u` and a colon without being a credential.
    #[test]
    fn another_curl_flags_glued_value_is_kept() {
        for flag in ["-durl=https://example.com", "-Fupload=a:b", "-Acurl/8:test"] {
            let command = format!("curl {flag} https://x");
            assert_eq!(redact(&command), command);
            assert_eq!(redact_args(&["curl", flag]), ["curl", flag]);
        }
    }

    /// sshpass's `-p` rule stops at the command it runs, and curl's `--user-agent` is not a
    /// credential.
    #[test]
    fn the_wrapped_command_and_user_agent_keep_their_values() {
        for command in [
            "sshpass -e ssh -p 2222 host",
            "sshpass -f pwfile ssh -p 2222 host",
            "curl --user-agent=Foo:bar https://x",
            "curl -u alice https://example.com",
        ] {
            assert_eq!(redact(command), command);
        }
    }

    #[test]
    fn a_secret_in_prose_goes_only_when_it_looks_like_one() {
        assert_eq!(
            redact(&format!("my password is {PASSWORD}")),
            "my password is <redacted>"
        );
        assert_eq!(
            redact(&format!("the token is:{PASSWORD}")),
            "the token is:<redacted>"
        );
        // The word after the value is not part of it, and survives.
        assert_eq!(
            redact(&format!("my password is {PASSWORD} for the db")),
            "my password is <redacted> for the db"
        );
        // The word after one value may start the next secret.
        assert_eq!(
            redact(&format!("the token is expired password is {PASSWORD}")),
            "the token is expired password is <redacted>"
        );
        assert_eq!(
            redact(&format!("password is {PASSWORD} token is tok9876")),
            "password is <redacted> token is <redacted>"
        );
        // A plain word cannot be told from a sentence, so it stays (documented, accepted).
        for sentence in [
            "my password is swordfish please",
            "the secret is that we cache",
            "the token is generated by the server",
            "this token is per-request",
            "The access token is short-lived",
            "the token was consumed",
            // A length, not a secret.
            "the password is 12 characters long",
        ] {
            assert_eq!(redact(sentence), sentence);
        }
    }

    #[test]
    fn an_argument_list_keeps_only_a_prompting_clients_database() {
        assert_eq!(
            redact_args(&["psql", "--password", "mydb"]),
            ["psql", "--password", "mydb"]
        );
        assert_eq!(
            redact_args(&["migrate", "--host", "mysql", "--password", PASSWORD]),
            ["migrate", "--host", "mysql", "--password", REDACTED]
        );
        assert_eq!(
            redact_args(&["pg_dump", "--no-password", "mydb"]),
            ["pg_dump", "--no-password", "mydb"]
        );
        assert_eq!(
            redact_args(&["tool", "--token", PASSWORD]),
            ["tool", "--token", REDACTED]
        );
    }

    /// `docker login` takes its password glued on, and a value an earlier rule redacted in part goes
    /// whole, while a finished placeholder is not counted again.
    #[test]
    fn argument_lists_redact_glued_and_partly_redacted_values() {
        for (args, expected) in [
            (vec!["docker", "login", "-phunter2x"], "-p<redacted>"),
            (vec!["docker", "login", "-p=hunter2x"], "-p=<redacted>"),
            (vec!["tool", "--password", "prefix_<redacted>"], REDACTED),
            (
                vec!["curl", "-u", "alice:secret_<redacted>"],
                "alice:<redacted>",
            ),
            (vec!["mysql", "-psecret_<redacted>"], "-p<redacted>"),
        ] {
            let once = redact_args(&args);
            assert_eq!(once.last().map(String::as_str), Some(expected), "{args:?}");
            let items: Vec<Value> = once.into_iter().map(Value::String).collect();
            let mut second = ShareRedactionTally::new();
            assert_eq!(redact_flag_arguments(&items, &mut second), items);
            assert!(second.is_empty(), "a second pass counts nothing: {args:?}");
        }
    }

    /// A known client's password value in an argument list is redacted, while the command
    /// sshpass runs keeps its `-p` port and the prompting-client exception still applies.
    #[test]
    fn argument_lists_redact_a_clients_password() {
        let glued_mysql = format!("-p{PASSWORD}");
        assert_eq!(
            redact_args(&["mysql", "-u", "root", glued_mysql.as_str(), "db"]),
            ["mysql", "-u", "root", "-p<redacted>", "db"]
        );
        assert_eq!(
            redact_args(&["sshpass", "-p", PASSWORD, "ssh", "host"]),
            ["sshpass", "-p", REDACTED, "ssh", "host"]
        );
        assert_eq!(
            redact_args(&["redis-cli", "-a", PASSWORD, "ping"]),
            ["redis-cli", "-a", REDACTED, "ping"]
        );
        assert_eq!(
            redact_args(&[
                "docker",
                "login",
                "-u",
                "bob",
                "-p",
                PASSWORD,
                "registry.example.com"
            ]),
            [
                "docker",
                "login",
                "-u",
                "bob",
                "-p",
                REDACTED,
                "registry.example.com"
            ]
        );
        let curl_pair = format!("alice:{PASSWORD}");
        assert_eq!(
            redact_args(&["curl", "-u", curl_pair.as_str(), "https://x"]),
            ["curl", "-u", "alice:<redacted>", "https://x"]
        );

        let kept = redact_args(&["sshpass", "-e", "ssh", "-p", "2222", "host"]);
        assert_eq!(kept, ["sshpass", "-e", "ssh", "-p", "2222", "host"]);
        assert!(kept.iter().any(|value| value.as_str() == "2222"));

        let glued_cluster = format!("-sualice:{PASSWORD}");
        assert_eq!(
            redact_args(&["curl", glued_cluster.as_str()]),
            ["curl", "-sualice:<redacted>"]
        );
        let glued_user = format!("--user=alice:{PASSWORD}");
        assert_eq!(
            redact_args(&["curl", glued_user.as_str()]),
            ["curl", "--user=alice:<redacted>"]
        );
        assert_eq!(
            redact_args(&["mysql", "-u", "root", "--password", "mydb"]),
            ["mysql", "-u", "root", "--password", "mydb"]
        );

        // A second pass changes and counts nothing, including `-p<redacted>`.
        let first: Vec<Value> = redact_args(&["mysql", "-u", "root", glued_mysql.as_str(), "db"])
            .into_iter()
            .map(Value::String)
            .collect();
        let mut tally = ShareRedactionTally::new();
        let second = redact_flag_arguments(&first, &mut tally);
        assert_eq!(second, first);
        assert!(tally.is_empty(), "a second pass counts nothing");
    }

    /// The argument-list pass under `redact_share_value`, as `/share` calls it on a tool call.
    #[test]
    fn share_value_redacts_an_argument_list_clients_password() {
        use super::super::share_redaction::ShareRedactionContext;

        let context = ShareRedactionContext {
            home_directory: "/home/someone".into(),
            user_name: "someone".into(),
            host_name: "box.local".into(),
            extra_literals: Vec::new(),
        };
        let curl_pair = format!("alice:{PASSWORD}");
        let mut tally = ShareRedactionTally::new();
        let redacted = super::super::share_redaction_value::redact_share_value(
            &serde_json::json!(["curl", "-u", curl_pair, "https://x"]),
            &context,
            &mut tally,
        )
        .to_string();
        assert!(!redacted.contains(PASSWORD), "{redacted}");
        assert!(redacted.contains("alice:<redacted>"), "{redacted}");
        let mut tally = ShareRedactionTally::new();
        let kept = super::super::share_redaction_value::redact_share_value(
            &serde_json::json!(["sshpass", "-e", "ssh", "-p", "2222", "host"]),
            &context,
            &mut tally,
        )
        .to_string();
        assert!(kept.contains("2222"), "{kept}");
    }
}
