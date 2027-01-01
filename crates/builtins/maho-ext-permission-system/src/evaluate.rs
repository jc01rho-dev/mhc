use crate::{
    external_pattern::{ExternalPathMatcher, create_external_path_matcher, matches_path_text},
    types::{Action, Rule},
    wildcard,
};

/// The permissions whose targets are paths.
pub(crate) const PATH_PERMISSIONS: [&str; 6] = [
    "read",
    "edit",
    "list",
    "grep",
    "external_directory",
    "credential_file",
];

/// Last match wins over every ruleset; `external_directory` rules also match by filesystem
/// identity (senpi#4351) through [`create_external_path_matcher`].
pub fn evaluate(permission: &str, pattern: &str, rulesets: &[&[Rule]]) -> Rule {
    evaluate_patterns(permission, &[pattern], rulesets)
}

/// [`evaluate`] for a target with several spellings: a rule matching any of them matches.
pub fn evaluate_patterns(permission: &str, patterns: &[&str], rulesets: &[&[Rule]]) -> Rule {
    let matcher =
        (permission == "external_directory").then(|| create_external_path_matcher(false, None));
    evaluate_with(permission, patterns, rulesets, matcher.as_ref(), None)
}

/// [`evaluate_patterns`] for a call whose opened file is known: `covers` tells whether a rule governs that file.
pub fn evaluate_opened(
    permission: &str,
    patterns: &[&str],
    ruleset: &[Rule],
    covers: &dyn Fn(&Rule) -> bool,
) -> Rule {
    evaluate_with(permission, patterns, &[ruleset], None, Some(covers))
}

/// Evaluate a lexical spelling without letting a resolved rule erase its ancestry.
pub fn evaluate_external_spelling(
    patterns: &[&str],
    ruleset: &[Rule],
    canonical_case: Option<&dyn Fn(&str) -> String>,
) -> Rule {
    let matcher = create_external_path_matcher(true, canonical_case);
    evaluate_with(
        "external_directory",
        patterns,
        &[ruleset],
        Some(&matcher),
        None,
    )
}

fn evaluate_with(
    permission: &str,
    patterns: &[&str],
    rulesets: &[&[Rule]],
    external: Option<&ExternalPathMatcher<'_>>,
    covers: Option<&dyn Fn(&Rule) -> bool>,
) -> Rule {
    // An untrusted project's rules only narrow the layers before them (senpi#8333). With no narrow-only rule the
    // decision is exactly `evaluate_last_match` over `rulesets`, so only a ruleset holding one pays for the copy.
    let narrowing = rulesets
        .iter()
        .any(|rules| rules.iter().any(|rule| rule.narrow_only));
    let matched = if narrowing {
        let flattened = crate::config::merge(rulesets);
        crate::config::last_match_narrowed(&flattened, |rules| {
            evaluate_last_match(permission, patterns, &[rules], external, covers)
                .and_then(|decided| rules.iter().rposition(|rule| *rule == decided))
        })
        .map(|index| flattened[index].clone())
    } else {
        evaluate_last_match(permission, patterns, rulesets, external, covers)
    };
    // When the path-identity worker was unavailable, identity-based deny rules could not be checked:
    // fail closed to Deny if any deny rule exists for this permission, and never return Allow.
    if external.is_some_and(ExternalPathMatcher::worker_unavailable) {
        if let Some(rule) = matched.as_ref().filter(|rule| rule.action == Action::Deny) {
            return rule.clone();
        }
        if let Some(deny) = rulesets
            .iter()
            .rev()
            .flat_map(|rules| rules.iter().rev())
            .find(|rule| {
                rule.action == Action::Deny && wildcard::matches(permission, &rule.permission)
            })
        {
            return deny.clone();
        }
        return Rule {
            preset: false,
            narrow_only: false,
            action: Action::Ask,
            permission: permission.into(),
            pattern: "*".into(),
        };
    }
    matched.unwrap_or_else(|| Rule {
        preset: false,
        narrow_only: false,
        action: Action::Ask,
        permission: permission.into(),
        pattern: "*".into(),
    })
}
/// The last matching rule across `rulesets` in order, or `None` when no rule matches (senpi#6918 asks the
/// preset and user layers separately, so the no-match case must stay distinguishable from a matched ask).
/// `covers`, given when the opened file is known, tells whether a rule governs that file.
pub fn evaluate_last_match(
    permission: &str,
    patterns: &[&str],
    rulesets: &[&[Rule]],
    external: Option<&ExternalPathMatcher<'_>>,
    covers: Option<&dyn Fn(&Rule) -> bool>,
) -> Option<Rule> {
    let windows_path = cfg!(windows) && PATH_PERMISSIONS.contains(&permission);
    rulesets
        .iter()
        .rev()
        .flat_map(|rules| rules.iter().rev())
        .find(|rule| {
            wildcard::matches(permission, &rule.permission)
                && (patterns.iter().any(|pattern| {
                    let text = matches_pattern(pattern, &rule.pattern, windows_path)
                        && !(covers.is_some() && allows_by_spelling_alone(rule, pattern));
                    text || external
                        .is_some_and(|external| external.matches(pattern, &rule.pattern))
                }) || covers.is_some_and(|covers| covers(rule)))
        })
        .cloned()
}

/// `docs/../secret/x` and `docs/link` read like `docs/*` but may open `secret/x`: where the opened file is known, only
/// that file can earn such a spelling an allow. A rule holding exactly the text of the call still allows it, since that
/// is how an "Allow always" answer for a quoted or `@` spelling is stored. A leading `~` is the home directory for one
/// tool and a folder of the project for another, so its text shows nothing either.
/// SAFETY-DIVERGENCE(permission-system/identity-decision.ts): upstream lets an allow glob match the text of a link.
fn allows_by_spelling_alone(rule: &Rule, value: &str) -> bool {
    rule.action == Action::Allow
        && rule.pattern != "*"
        && (rule.pattern.contains(['*', '?'])
            || value.starts_with('~')
            || value.split(['/', '\\']).any(|part| part == ".."))
}

fn matches_pattern(value: &str, pattern: &str, windows_path: bool) -> bool {
    matches_path_text(value, pattern, windows_path)
        || pattern
            .strip_suffix(" *")
            .is_some_and(|prefix| matches_path_text(value, prefix, windows_path))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ext_rule(pattern: &str, action: Action) -> Rule {
        Rule {
            preset: false,
            narrow_only: false,
            permission: "external_directory".into(),
            pattern: pattern.into(),
            action,
        }
    }

    #[test]
    fn worker_unavailable_fails_closed_to_deny_when_a_deny_rule_exists() {
        let rules = [
            ext_rule("/secret/*", Action::Deny),
            ext_rule("*", Action::Allow),
        ];
        let matcher = create_external_path_matcher(false, None);
        matcher.mark_worker_unavailable();
        let decided = evaluate_with(
            "external_directory",
            &["/tmp/alias"],
            &[&rules],
            Some(&matcher),
            None,
        );
        assert_eq!(decided.action, Action::Deny);
    }

    #[test]
    fn worker_unavailable_downgrades_allow_to_ask_without_deny_rules() {
        let rules = [ext_rule("*", Action::Allow)];
        let matcher = create_external_path_matcher(false, None);
        matcher.mark_worker_unavailable();
        let decided = evaluate_with(
            "external_directory",
            &["/tmp/alias"],
            &[&rules],
            Some(&matcher),
            None,
        );
        assert_eq!(decided.action, Action::Ask);
    }
}
