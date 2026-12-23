use super::*;
use crate::theme::ColorMode;

fn fixture() -> FooterComponent {
    FooterComponent::new(FooterSnapshot {
        cwd: "/home/test/work".into(),
        home: Some("/home/test".into()),
        session_name: Some("memo".into()),
        branch: Some("main".into()),
        cost: 0.25,
        context_window: 200_000.,
        context_tokens: Some(1000.),
        context_percent: Some(0.5),
        model_id: Some("claude-opus".into()),
        provider: Some("anthropic".into()),
        reasoning: true,
        thinking_level: Some("medium".into()),
        ..Default::default()
    })
}
fn fresh(footer: &FooterComponent, width: usize, theme: &Theme) -> Vec<String> {
    let mut fresh = FooterComponent::new(footer.snapshot.clone());
    fresh.now_ms = footer.now_ms;
    fresh.auto_compact_enabled = footer.auto_compact_enabled;
    fresh.compaction_delegated = footer.compaction_delegated;
    fresh.render(width, theme).expect("fresh footer")
}

#[test]
fn footer_memo_tracks_each_input_and_accumulated_changes() {
    let theme = Theme::builtin("dark", ColorMode::Truecolor).expect("theme");
    let changes: &[fn(&mut FooterComponent)] = &[
        |f| {
            f.snapshot.cache_read = 600.;
            f.snapshot.cache_write = 10.;
            f.snapshot.latest_cache_hit_rate = Some(37.5);
        },
        |f| f.snapshot.cost = 0.75,
        |f| f.snapshot.cost_unknown = true,
        |f| f.snapshot.subagent_cost = Some(1.27),
        |f| {
            f.snapshot.context_percent = Some(91.2);
            f.snapshot.context_tokens = Some(182_400.);
        },
        |f| f.snapshot.context_window = 300_000.,
        |f| f.snapshot.branch = Some("feature/memo".into()),
        |f| f.snapshot.session_name = Some("renamed".into()),
        |f| f.snapshot.cwd = "/elsewhere/project".into(),
        |f| f.snapshot.home = Some("/elsewhere".into()),
        |f| f.snapshot.model_id = Some("other-model".into()),
        |f| {
            f.snapshot.provider = Some("other-provider".into());
            f.snapshot.provider_count = 2;
        },
        |f| f.snapshot.reasoning = false,
        |f| {
            f.snapshot.reasoning = true;
            f.snapshot.thinking_level = Some("high".into());
        },
        |f| f.snapshot.fast_mode = true,
        |f| f.snapshot.subscription = true,
        |f| f.snapshot.account_suffix = "@work".into(),
        |f| f.snapshot.pending_model_id = Some("pending".into()),
        |f| f.set_auto_compact_enabled(false),
        |f| f.set_compaction_delegated(true),
        |f| {
            f.snapshot
                .extension_statuses
                .insert("build".into(), "compiling".into());
        },
    ];
    let mut accumulated = fixture();
    accumulated.render(160, &theme).expect("initial");
    for change in changes {
        let mut footer = fixture();
        let before = footer.render(160, &theme).expect("initial");
        assert_eq!(footer.render(160, &theme).expect("repeat"), before);
        change(&mut footer);
        let after = footer.render(160, &theme).expect("changed");
        assert_ne!(after, before);
        assert_eq!(after, fresh(&footer, 160, &theme));
        change(&mut accumulated);
        assert_eq!(
            accumulated.render(160, &theme).expect("accumulated"),
            fresh(&accumulated, 160, &theme)
        );
    }
}

#[test]
fn footer_memo_rebuilds_for_width_theme_and_invalidation() {
    let mut footer = fixture();
    // The fork folds optional statuses; use a pinned status to exercise truncation instead.
    footer.snapshot.extension_statuses.insert(
        BADGE_STATUS_KEY.into(),
        "compiling every package of the workspace".into(),
    );
    let dark = Theme::builtin("dark", ColorMode::Truecolor).expect("dark");
    let light = Theme::builtin("light", ColorMode::Truecolor).expect("light");
    let first = footer.render(24, &dark).expect("initial");
    let narrow = footer.render(16, &dark).expect("narrow");
    assert_ne!(first[1], narrow[1]);
    assert_eq!(narrow, fresh(&footer, 16, &dark));
    let changed = footer.render(16, &light).expect("light");
    assert_ne!(changed[1], narrow[1]);
    assert_eq!(changed, fresh(&footer, 16, &light));
    footer.invalidate();
    assert!(footer.main_memo.borrow().is_none());
    assert!(footer.status_memo.borrow().is_none());
    assert!(footer.cwd_memo.borrow().is_none());
    assert!(footer.model_memo.borrow().is_none());
    assert_eq!(footer.render(16, &light).expect("invalidated"), changed);
}

#[test]
fn footer_status_change_reuses_main_line_and_cost_change_reuses_status() {
    let theme = Theme::builtin("dark", ColorMode::Truecolor).expect("theme");
    let mut footer = fixture();
    footer.render(160, &theme).expect("initial");
    let main = footer
        .main_memo
        .borrow()
        .as_ref()
        .expect("main")
        .line
        .as_ptr();
    footer
        .snapshot
        .extension_statuses
        .insert("build".into(), "compiling".into());
    footer.render(160, &theme).expect("status change");
    assert_eq!(
        main,
        footer
            .main_memo
            .borrow()
            .as_ref()
            .expect("main")
            .line
            .as_ptr()
    );
    let status = footer
        .status_memo
        .borrow()
        .as_ref()
        .expect("status")
        .lines
        .as_ptr();
    footer.snapshot.cost += 1.;
    footer.render(160, &theme).expect("cost change");
    assert_eq!(
        status,
        footer
            .status_memo
            .borrow()
            .as_ref()
            .expect("status")
            .lines
            .as_ptr()
    );
}
