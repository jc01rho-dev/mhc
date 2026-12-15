//! `mhc mcp <add|remove|list|login|logout>` argument parsing (senpi `mcp/cli-args.ts`).
//!
//! The grammar is upstream's: long options, `-l` as the one short alias, `--opt=value` inline values,
//! repeatable list options, and `--` ending the parse so a stdio server's own command and flags pass
//! through untouched.
use std::collections::{BTreeMap, BTreeSet};

/// What an option consumes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum McpCliOptionKind {
    Flag,
    Value,
    List,
}

/// A usage mistake: the caller prints it with the help hint and exits 1 (upstream `McpCliUsageError`).
#[derive(Debug, PartialEq, Eq)]
pub struct McpCliUsageError(pub String);

impl std::fmt::Display for McpCliUsageError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(&self.0)
    }
}

impl std::error::Error for McpCliUsageError {}

/// The parsed command line (upstream `ParsedMcpCliArgs`).
#[derive(Debug, Default, PartialEq, Eq)]
pub struct ParsedMcpCliArgs {
    pub positionals: Vec<String>,
    /// Everything after `--`, passed through unparsed (a stdio server's own command and flags).
    pub rest: Vec<String>,
    pub flags: BTreeSet<String>,
    pub values: BTreeMap<String, String>,
    pub lists: BTreeMap<String, Vec<String>>,
}

/// `-l` is the only short spelling; every other name must be long.
fn short_alias(raw: &str) -> Option<&'static str> {
    (raw == "-l").then_some("local")
}

fn split_inline_value(arg: &str) -> (&str, Option<&str>) {
    match arg.find('=') {
        Some(equals) if equals > 2 && arg.starts_with("--") => {
            (&arg[..equals], Some(&arg[equals + 1..]))
        }
        _ => (arg, None),
    }
}

/// Parses `args` against `spec` (upstream `parseMcpCliArgs`).
pub fn parse_mcp_cli_args(
    args: &[String],
    spec: &[(&str, McpCliOptionKind)],
) -> Result<ParsedMcpCliArgs, McpCliUsageError> {
    let kind_of = |name: &str| {
        spec.iter()
            .find(|(option, _)| *option == name)
            .map(|(_, kind)| *kind)
    };
    let mut parsed = ParsedMcpCliArgs::default();
    let mut index = 0;
    while index < args.len() {
        let arg = args[index].as_str();
        if arg == "--" {
            parsed.rest = args[index + 1..].to_vec();
            return Ok(parsed);
        }
        if !arg.starts_with('-') {
            parsed.positionals.push(arg.to_owned());
            index += 1;
            continue;
        }
        let (raw_name, inline) = split_inline_value(arg);
        let alias = short_alias(raw_name);
        let name = alias.unwrap_or_else(|| raw_name.trim_start_matches("--"));
        let Some(kind) = kind_of(name) else {
            return Err(McpCliUsageError(format!("Unknown option {raw_name}.")));
        };
        if kind == McpCliOptionKind::Flag {
            if inline.is_some() {
                return Err(McpCliUsageError(format!("--{name} takes no value.")));
            }
            parsed.flags.insert(name.to_owned());
            index += 1;
            continue;
        }
        let value = match inline {
            Some(value) => value.to_owned(),
            None => {
                index += 1;
                args.get(index)
                    .cloned()
                    .ok_or_else(|| McpCliUsageError(format!("--{name} needs a value.")))?
            }
        };
        if kind == McpCliOptionKind::Value {
            parsed.values.insert(name.to_owned(), value);
        } else {
            parsed.lists.entry(name.to_owned()).or_default().push(value);
        }
        index += 1;
    }
    Ok(parsed)
}

/// `--env KEY=VALUE` / `--header KEY=VALUE` pairs; a pair without `=` is a usage mistake.
pub fn parse_mcp_cli_pairs(
    option: &str,
    pairs: Option<&Vec<String>>,
) -> Result<Option<BTreeMap<String, String>>, McpCliUsageError> {
    let Some(pairs) = pairs else {
        return Ok(None);
    };
    let mut out = BTreeMap::new();
    for pair in pairs {
        let Some((key, value)) = pair.split_once('=').filter(|(key, _)| !key.is_empty()) else {
            return Err(McpCliUsageError(format!("--{option} expects KEY=VALUE.")));
        };
        out.insert(key.to_owned(), value.to_owned());
    }
    Ok(Some(out))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(items: &[&str]) -> Vec<String> {
        items.iter().map(|item| (*item).to_owned()).collect()
    }

    const ADD: &[(&str, McpCliOptionKind)] = &[
        ("local", McpCliOptionKind::Flag),
        ("url", McpCliOptionKind::Value),
        ("env", McpCliOptionKind::List),
        ("description", McpCliOptionKind::Value),
    ];

    // senpi cli-args: `-l` is the only short alias, `--opt=value` is inline, and `--` ends the parse so a
    // stdio server's own flags reach it unharmed.
    #[test]
    fn flags_values_lists_short_alias_and_the_terminator_parse() {
        let parsed = parse_mcp_cli_args(
            &args(&[
                "fx",
                "-l",
                "--url=https://example.test/mcp",
                "--env",
                "A=1",
                "--env",
                "B=2",
                "--",
                "node",
                "--experimental",
            ]),
            ADD,
        )
        .unwrap();
        assert_eq!(parsed.positionals, vec!["fx".to_owned()]);
        assert!(parsed.flags.contains("local"));
        assert_eq!(
            parsed.values.get("url").map(String::as_str),
            Some("https://example.test/mcp")
        );
        assert_eq!(
            parsed.lists["env"],
            vec!["A=1".to_owned(), "B=2".to_owned()]
        );
        assert_eq!(
            parsed.rest,
            vec!["node".to_owned(), "--experimental".to_owned()]
        );
    }

    #[test]
    fn an_unknown_option_and_a_missing_value_are_usage_errors() {
        assert_eq!(
            parse_mcp_cli_args(&args(&["--bogus"]), ADD).unwrap_err(),
            McpCliUsageError("Unknown option --bogus.".into())
        );
        assert_eq!(
            parse_mcp_cli_args(&args(&["--url"]), ADD).unwrap_err(),
            McpCliUsageError("--url needs a value.".into())
        );
        // A non-aliased short flag is not silently accepted as long.
        assert_eq!(
            parse_mcp_cli_args(&args(&["-x"]), ADD).unwrap_err(),
            McpCliUsageError("Unknown option -x.".into())
        );
    }

    #[test]
    fn pairs_require_key_equals_value() {
        assert_eq!(
            parse_mcp_cli_pairs("env", Some(&args(&["A=1", "B=x=y"]))).unwrap(),
            Some(BTreeMap::from([
                ("A".to_owned(), "1".to_owned()),
                ("B".to_owned(), "x=y".to_owned())
            ]))
        );
        assert_eq!(
            parse_mcp_cli_pairs("env", Some(&args(&["novalue"]))).unwrap_err(),
            McpCliUsageError("--env expects KEY=VALUE.".into())
        );
        assert_eq!(
            parse_mcp_cli_pairs("env", Some(&args(&["=1"]))).unwrap_err(),
            McpCliUsageError("--env expects KEY=VALUE.".into())
        );
        assert_eq!(parse_mcp_cli_pairs("env", None).unwrap(), None);
    }
}
