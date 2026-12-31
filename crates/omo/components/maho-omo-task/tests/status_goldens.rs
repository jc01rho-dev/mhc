use maho_omo_task::status_row_format::{
    background_widget_rows, build_widget_rows, format_task_row,
};
use senpi_task::state::TaskRunStats;
use serde_json::Value;
use std::collections::BTreeMap;
#[test]
fn task_rows_match_pinned_upstream_status_goldens() {
    let fixture: Value = serde_json::from_str(include_str!("golden/status-rows.json"))
        .expect("generated status fixture");
    for case in fixture["cases"].as_array().expect("cases") {
        let record =
            senpi_task::store::parse_task_record(&case["record"], "status golden", &mut Vec::new())
                .expect("record");
        let records = [record.clone()];
        let activity = BTreeMap::from([(
            record.task_id.clone(),
            case["activity"].as_str().expect("activity").into(),
        )]);
        let stats: Option<TaskRunStats> = case
            .get("stats")
            .map(|stats| serde_json::from_value(stats.clone()).expect("stats"));
        assert_eq!(
            format_task_row(&record, None),
            case["taskRow"].as_str().expect("task row")
        );
        assert_eq!(
            build_widget_rows(&records),
            serde_json::from_value::<Vec<String>>(case["staticRows"].clone()).expect("static rows")
        );
        for render in case["renders"].as_array().expect("renders") {
            let width = usize::try_from(render["width"].as_u64().expect("width")).expect("width");
            let expected: Vec<String> =
                serde_json::from_value(render["rows"].clone()).expect("rows");
            assert_eq!(
                background_widget_rows(&records, &activity, 2250, &|_| stats.clone(), Some(width)),
                expected,
                "{} width {width}",
                case["name"]
            );
        }
    }
}

#[test]
fn the_live_row_counts_run_time_from_the_start_and_reads_queued_while_pending() {
    use senpi_task::state::*;
    let now = 1_783_382_460_000i64; // 2026-07-07T00:01:00Z
    let mut queued = create_task_record(TaskRecordInput::default(), Some(1)).unwrap();
    queued.task_id = "st_queued".into();
    queued.status = TaskStatus::Running;
    queued.created_at = "2026-07-07T00:00:00.000Z".into();
    queued.started_at = Some("2026-07-07T00:00:57.000Z".into());
    let mut unstarted = create_task_record(TaskRecordInput::default(), Some(1)).unwrap();
    unstarted.task_id = "st_unstarted".into();
    unstarted.status = TaskStatus::Running;
    unstarted.created_at = "2026-07-07T00:00:00.000Z".into();
    let mut waiting = create_task_record(TaskRecordInput::default(), Some(1)).unwrap();
    waiting.task_id = "st_waiting".into();
    waiting.created_at = "2026-07-07T00:00:00.000Z".into();
    let no_stats = |_: &str| -> Option<TaskRunStats> { None };
    let rows = background_widget_rows(
        &[queued, unstarted],
        &BTreeMap::new(),
        now,
        &no_stats,
        Some(220),
    );
    let tails: Vec<&str> = rows
        .iter()
        .map(|row| row.rsplit(" · ").next().unwrap_or(""))
        .collect();
    assert_eq!(tails, vec!["3s", "1m 0s"]);
    let row =
        background_widget_rows(&[waiting], &BTreeMap::new(), now, &no_stats, Some(220)).remove(0);
    assert!(row.ends_with(" · queued · 1m 0s"), "{row}");
}

#[test]
fn an_unreadable_start_time_falls_back_to_the_creation_time() {
    use senpi_task::state::*;
    let now = 1_783_382_460_000i64;
    let mut record = create_task_record(TaskRecordInput::default(), Some(1)).unwrap();
    record.task_id = "st_unreadable".into();
    record.status = TaskStatus::Running;
    record.created_at = "2026-07-07T00:00:00.000Z".into();
    record.started_at = Some("not a timestamp".into());
    let no_stats = |_: &str| -> Option<TaskRunStats> { None };
    let row =
        background_widget_rows(&[record], &BTreeMap::new(), now, &no_stats, Some(220)).remove(0);
    assert!(row.ends_with(" · 1m 0s"), "{row}");
}

#[test]
fn parent_fallback_status_distinguishes_selected_from_observed() {
    use senpi_task::state::*;
    let mut record = create_task_record(TaskRecordInput::default(), Some(1)).unwrap();
    record.parent_model = Some("provider/parent".into());
    record.parent_model_fallback = Some(ParentModelFallback {
        phase: None,
        from_model: "provider/child".into(),
        reason: ParentModelFallbackReason::UsageLimit,
        at: "now".into(),
        detail: None,
        resets: Some("2 days".into()),
        interrupted_tools: None,
    });
    record.resolved_model = Some(ResolvedModelRecord {
        provider: "provider".into(),
        model_id: "parent".into(),
        display: "provider/parent".into(),
        source: ResolvedModelSource::Category,
        variant: None,
        reasoning_effort: None,
        reasoning: None,
        service_tier: None,
    });
    let switching = format_task_row(&record, None);
    assert!(switching.contains("parent-model:switching, usage limit, resets 2 days"));
    record.effective_model = Some(EffectiveModelRecord {
        provider: "provider".into(),
        model_id: "parent".into(),
        display: "provider/parent".into(),
        source: EffectiveModelSource::Fallback,
        switched_by_operator: None,
        variant: None,
        reasoning_effort: None,
        reasoning: None,
        service_tier: None,
    });
    let observed = format_task_row(&record, None);
    assert!(observed.contains("parent-model:usage limit, resets 2 days"));
    assert!(!observed.contains("switching"));
}
