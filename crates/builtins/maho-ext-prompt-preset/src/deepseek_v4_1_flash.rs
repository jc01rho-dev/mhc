//! Port of `prompt-preset/deepseek-v4-1-flash.ts` (senpi#7100 / senpi#7109), rendered by the shared rule-table
//! renderer (senpi 35b6f67742).

pub use crate::deepseek_v4_1_flash_rules::{
    DEEPSEEK_V41_FLASH_SECTIONS, DeepseekV41FlashRule, deepseek_v41_flash_rules,
};
use crate::rule_table::{RuleTable, RuleTablePrompt, build_rule_table_prompt};
use maho_core::dynamic_prompt::build::BuildDynamicSystemPromptOptions;

fn deepseek_v41_flash_opening(app_name: &str) -> String {
    format!(
        "You are {app_name}, a coding agent working in the user's workspace. You carry the user's goal to a finished, verified result: they hand you a problem and come back to find it solved."
    )
}

pub fn build_deepseek_v41_flash_prompt(
    options: BuildDynamicSystemPromptOptions<'_>,
) -> RuleTablePrompt {
    let rules = deepseek_v41_flash_rules();
    let table = RuleTable {
        rules: &rules,
        sections: &DEEPSEEK_V41_FLASH_SECTIONS,
        list_sections: &["Code", "Limits"],
        opening: deepseek_v41_flash_opening,
    };
    build_rule_table_prompt(options, &table)
}
