//! senpi 49c16eeee8 (reland of 12756ec45b): the read-wide-once rule and the binding eval routing text.

use maho_core::dynamic_prompt::{PromptSurface, build::BuildDynamicSystemPromptOptions};
use maho_ext_prompt_preset::gpt_6_astra::{GPT6_ASTRA_RULES, build_gpt6_astra_prompt};
use maho_ext_prompt_preset::gpt_eval_routing::build_gpt_eval_routing_tuning;

const READ_WIDE_ONCE: &str = "Read the whole region a question touches in one call - the whole file when it fits the read limit - and work from that copy; re-read a file only after it changed, never page back through it a few dozen lines at a time.";

fn core_prompt() -> String {
    build_gpt6_astra_prompt(BuildDynamicSystemPromptOptions {
        surface: PromptSurface::Terminal,
        ..Default::default()
    })
}

fn at(prompt: &str, needle: &str) -> usize {
    prompt
        .find(needle)
        .unwrap_or_else(|| panic!("core prompt is missing {needle:?}"))
}

#[test]
fn the_rules_table_carries_read_wide_once_after_stay_direct_exceptions() {
    let index = GPT6_ASTRA_RULES
        .iter()
        .position(|rule| rule.id == "read-wide-once")
        .expect("read-wide-once rule exists");
    let rule = &GPT6_ASTRA_RULES[index];
    assert_eq!(rule.concern, "tool-orchestration");
    assert_eq!(rule.directive, READ_WIDE_ONCE);
    assert_eq!(
        GPT6_ASTRA_RULES[index - 1].id,
        "stay-direct-exceptions",
        "read-wide-once follows stay-direct-exceptions"
    );
}

#[test]
fn the_core_prompt_reads_wide_once_after_the_read_before_claiming_rule() {
    let prompt = core_prompt();
    let claimed = at(&prompt, "Read a file before claiming what it contains.");
    let wide = at(&prompt, READ_WIDE_ONCE);
    let lsp = at(&prompt, "Where LSP tools exist");
    let stop = at(
        &prompt,
        "Stop searching once a wave answers the question or two waves add nothing new",
    );
    assert!(
        claimed < wide,
        "read-wide-once follows the read-before-claiming rule"
    );
    assert!(wide < lsp, "read-wide-once precedes lsp-symbol-routing");
    assert!(
        lsp < stop,
        "lsp-symbol-routing precedes the stop-searching rule"
    );
}

#[test]
fn eval_routing_makes_the_tool_guidelines_binding_for_multi_call_work() {
    assert_eq!(
        build_gpt_eval_routing_tuning(),
        "When `eval` is available, its Tool Guidelines are binding for multi-call work: the independent reads, searches, symbol lookups, and probes a step already knows it needs go into one cell together, and a turn spent on a single read or search while the others are already known is a defect."
    );
    assert!(core_prompt().contains(build_gpt_eval_routing_tuning()));
}
