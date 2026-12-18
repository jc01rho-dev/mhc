use crate::{
    external_pattern::{ExternalPathMatcher, create_external_path_matcher},
    types::{Action, Rule},
    wildcard,
};

/// Last match wins over every ruleset; `external_directory` rules also match by filesystem
/// identity (senpi#4351) through [`create_external_path_matcher`].
pub fn evaluate(permission: &str, pattern: &str, rulesets: &[&[Rule]]) -> Rule {
    evaluate_patterns(permission, &[pattern], rulesets)
}

/// [`evaluate`] for a target with several spellings: a rule matching any of them matches.
pub fn evaluate_patterns(permission: &str, patterns: &[&str], rulesets: &[&[Rule]]) -> Rule {
    let matcher =
        (permission == "external_directory").then(|| create_external_path_matcher(false, None));
    evaluate_with(permission, patterns, rulesets, matcher.as_ref())
}

/// Evaluate a lexical spelling without letting a resolved rule erase its ancestry.
pub fn evaluate_external_spelling(
    patterns: &[&str],
    ruleset: &[Rule],
    canonical_case: Option<&dyn Fn(&str) -> String>,
) -> Rule {
    let matcher = create_external_path_matcher(true, canonical_case);
    evaluate_with("external_directory", patterns, &[ruleset], Some(&matcher))
}

fn evaluate_with(
    permission: &str,
    patterns: &[&str],
    rulesets: &[&[Rule]],
    external: Option<&ExternalPathMatcher<'_>>,
) -> Rule {
    // An untrusted project's rules only narrow the layers before them (senpi#8333). With no narrow-only rule the
    // decision is exactly `evaluate_last_match` over `rulesets`, so only a ruleset holding one pays for the copy.
    let narrowing = rulesets
        .iter()
        .any(|rules| rules.iter().any(|rule| rule.narrow_only));
    let matched = if narrowing {
        let flattened = crate::config::merge(rulesets);
        crate::config::last_match_narrowed(&flattened, |rules| {
            evaluate_last_match(permission, patterns, &[rules], external)
                .and_then(|decided| rules.iter().rposition(|rule| *rule == decided))
        })
        .map(|index| flattened[index].clone())
    } else {
        evaluate_last_match(permission, patterns, rulesets, external)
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
pub fn evaluate_last_match(
    permission: &str,
    patterns: &[&str],
    rulesets: &[&[Rule]],
    external: Option<&ExternalPathMatcher<'_>>,
) -> Option<Rule> {
    rulesets
        .iter()
        .rev()
        .flat_map(|rules| rules.iter().rev())
        .find(|rule| {
            wildcard::matches(permission, &rule.permission)
                && patterns.iter().any(|pattern| {
                    matches_pattern(pattern, &rule.pattern)
                        || external.is_some_and(|external| external.matches(pattern, &rule.pattern))
                })
        })
        .cloned()
}

fn matches_pattern(value: &str, pattern: &str) -> bool {
    wildcard::matches(value, pattern)
        || pattern
            .strip_suffix(" *")
            .is_some_and(|prefix| wildcard::matches(value, prefix))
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
        );
        assert_eq!(decided.action, Action::Ask);
    }
}
