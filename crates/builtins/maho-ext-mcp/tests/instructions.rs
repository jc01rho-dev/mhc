use maho_ext_mcp::instructions::*;
#[test]
fn empty_instructions_do_not_change_prompt() {
    assert!(inject_mcp_instructions("", "system").is_none());
    assert!(build_mcp_instructions_block([]).is_empty());
}
#[test]
fn instructions_are_escaped_and_capped_before_xml_expansion() {
    let text = format!("{}<", "a".repeat(3999));
    let block = build_mcp_instructions_block([("server\"", text.as_str())]);
    assert!(block.contains("server=\"server&quot;\""));
    assert!(block.contains(&format!("{}&lt;", "a".repeat(3999))));
}
#[test]
fn duplicate_injection_is_suppressed() {
    let block = build_mcp_instructions_block([("fx", "instruction")]);
    let injected = inject_mcp_instructions(&block, "system").unwrap();
    assert!(inject_mcp_instructions(&block, &injected).is_none());
}
#[test]
fn cache_reads_built_blocks_and_misses_before_a_build_or_stale_credentials() {
    use std::collections::BTreeMap;
    use std::sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    };
    let fresh = Arc::new(AtomicBool::new(true));
    let gate = fresh.clone();
    let credentials: Vec<Arc<dyn Fn() -> bool + Send + Sync>> =
        vec![Arc::new(move || gate.load(Ordering::SeqCst))];
    let snapshot = McpInstructionsSnapshot {
        merged: Some("merged block".to_owned()),
        by_session: BTreeMap::from([("alpha".to_owned(), "alpha block".to_owned())]),
    };
    let cache = McpInstructionsCache::new(snapshot, credentials);
    assert_eq!(cache.current(Some("alpha")).as_deref(), Some("alpha block"));
    assert_eq!(
        cache.current(Some("bravo")),
        None,
        "a session never rebuilt has no cached block"
    );
    assert_eq!(cache.current(None).as_deref(), Some("merged block"));
    fresh.store(false, Ordering::SeqCst);
    assert_eq!(
        cache.current(Some("alpha")),
        None,
        "stale credentials force a rebuild"
    );
    let unbuilt_merged = McpInstructionsCache::new(
        McpInstructionsSnapshot {
            merged: None,
            by_session: BTreeMap::from([("alpha".to_owned(), "alpha block".to_owned())]),
        },
        Vec::new(),
    );
    assert_eq!(unbuilt_merged.current(None), None);
    assert_eq!(McpInstructionsCache::default().current(Some("alpha")), None);
}
