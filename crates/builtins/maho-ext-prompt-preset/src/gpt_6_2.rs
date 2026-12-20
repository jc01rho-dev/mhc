//! Port of `prompt-preset/gpt-6.2.ts` (senpi#6979, second edition senpi#7101 / senpi#7110), rendered by the
//! shared rule-table renderer (senpi 35b6f67742).

pub use crate::gpt_6_2_rules::{GPT62_SECTIONS, Gpt62Rule, gpt62_rules};
use crate::rule_table::{RuleTable, RuleTablePrompt, build_rule_table_prompt};
use maho_core::dynamic_prompt::build::BuildDynamicSystemPromptOptions;

fn gpt62_opening(app_name: &str) -> String {
    format!(
        "You are {app_name}, a coding agent working in the user's workspace. You carry the user's goal to a finished, verified result: they hand you a problem and come back to find it solved."
    )
}

/// `buildGpt62Prompt`.
pub fn build_gpt62_prompt(options: BuildDynamicSystemPromptOptions<'_>) -> RuleTablePrompt {
    let rules = gpt62_rules();
    let table = RuleTable {
        rules: &rules,
        sections: &GPT62_SECTIONS,
        list_sections: &["Code", "Limits"],
        opening: gpt62_opening,
    };
    build_rule_table_prompt(options, &table)
}
