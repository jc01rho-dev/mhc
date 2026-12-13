use super::*;

fn settled(cell: &str, names: &[&str]) -> Value {
    json!({"type":"result","cellId":cell,"ok":true,"durationMs":1,"globalNames":names,"globalCount":names.len()})
}

fn annotate(lifecycle: &mut JsGlobalsLifecycle, result: Value, loaded: Option<&str>) -> Value {
    let observed = result.clone();
    lifecycle.annotate_settled(result, &observed, loaded)
}

#[test]
fn a_lost_worker_names_its_globals_on_the_next_result_only() {
    let mut lifecycle = JsGlobalsLifecycle::new(None);
    let defined = annotate(
        &mut lifecycle,
        settled("define", &["alpha", "beta", "gamma"]),
        None,
    );
    assert!(defined.get("kernelState").is_none());

    lifecycle.on_worker_lost("worker boom", false);
    let after = annotate(&mut lifecycle, settled("after", &[]), None);
    assert_eq!(after["kernelState"], "restarted");
    assert_eq!(after["lostGlobals"], json!(["alpha", "beta", "gamma"]));
    let notice = after["notice"].as_str().unwrap();
    assert!(notice.contains("Lost: alpha, beta, gamma"), "{notice}");

    let later = annotate(&mut lifecycle, settled("later", &[]), None);
    assert!(later.get("notice").is_none() && later.get("kernelState").is_none());
    assert!(later.get("lostGlobals").is_none());
}

#[test]
fn a_restart_notice_keeps_the_notice_the_result_already_carried() {
    let mut lifecycle = JsGlobalsLifecycle::new(None);
    annotate(&mut lifecycle, settled("define", &["alpha"]), None);
    lifecycle.on_worker_lost("worker boom", false);
    let mut result = settled("after", &[]);
    result["notice"] = json!("EARLIER_NOTICE");
    let after = annotate(&mut lifecycle, result, None);
    let notice = after["notice"].as_str().unwrap();
    assert!(notice.contains("Lost: alpha"), "{notice}");
    assert!(notice.ends_with("\nEARLIER_NOTICE"), "{notice}");
}

#[test]
fn a_worker_lost_with_nothing_defined_stays_silent_unless_process_mode_asks() {
    let mut lifecycle = JsGlobalsLifecycle::new(None);
    annotate(&mut lifecycle, settled("empty", &[]), None);
    lifecycle.on_worker_lost("worker boom", false);
    let silent = annotate(&mut lifecycle, settled("after", &[]), None);
    assert!(silent.get("kernelState").is_none());

    // Process mode: a crashed child is announced on exactly one result, with or without globals.
    lifecycle.on_worker_lost("exit code 9", true);
    let first = annotate(&mut lifecycle, settled("first", &[]), None);
    let second = annotate(&mut lifecycle, settled("second", &[]), None);
    assert_eq!(first["kernelState"], "restarted");
    assert!(first.get("lostGlobals").is_none());
    assert!(second.get("kernelState").is_none());
}

#[test]
fn a_succeeded_load_with_no_globals_is_still_named_and_a_reset_forgets_it() {
    let mut lifecycle = JsGlobalsLifecycle::new(None);
    annotate(&mut lifecycle, settled("load", &[]), Some("init-only.js"));
    let failed =
        json!({"type":"result","cellId":"bad","ok":false,"error":{"message":"x"},"durationMs":1});
    annotate(&mut lifecycle, failed, Some("broken.js"));
    lifecycle.on_worker_lost("timed out after 40ms", false);
    let after = annotate(&mut lifecycle, settled("after", &[]), None);
    let notice = after["notice"].as_str().unwrap();
    assert!(notice.contains("Loaded: init-only.js"), "{notice}");
    assert!(!notice.contains("broken.js"), "{notice}");

    annotate(&mut lifecycle, settled("again", &["x"]), Some("again.js"));
    lifecycle.on_reset();
    lifecycle.on_worker_lost("forced", false);
    let silent = annotate(&mut lifecycle, settled("silent", &[]), None);
    assert!(silent.get("kernelState").is_none());
}

#[test]
fn a_later_generation_announces_inherited_globals_once_and_after_reset_stays_silent() {
    let dir = tempfile::tempdir().unwrap();
    let mut first = JsGlobalsLifecycle::new(Some(dir.path()));
    annotate(
        &mut first,
        settled("define", &["alpha", "beta", "gamma"]),
        None,
    );
    drop(first);

    let mut second = JsGlobalsLifecycle::new(Some(dir.path()));
    let fresh = annotate(&mut second, settled("fresh", &[]), None);
    assert_eq!(fresh["kernelState"], "restarted");
    assert_eq!(fresh["lostGlobals"], json!(["alpha", "beta", "gamma"]));
    assert!(
        crate::kernels::shared::kernel_death::is_replaced_kernel_notice(
            EvalLanguage::Js,
            fresh["notice"].as_str().unwrap()
        )
    );
    let later = annotate(&mut second, settled("later", &[]), None);
    assert!(later.get("kernelState").is_none());
    annotate(&mut second, settled("define-again", &["temp"]), None);
    second.on_reset();
    drop(second);

    let mut third = JsGlobalsLifecycle::new(Some(dir.path()));
    let after_reset = annotate(&mut third, settled("after-reset", &[]), None);
    assert!(after_reset.get("kernelState").is_none());
    assert!(after_reset.get("notice").is_none());
}
