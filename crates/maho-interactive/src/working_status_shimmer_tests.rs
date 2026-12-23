use super::*;
use crate::theme::{ColorMode, Theme};

#[test]
fn shimmer_truecolor_cell_is_bold_in_the_blend_of_dim_and_text() {
    let mut shimmer = WorkingStatusShimmer::default();
    let palette = shimmer.palette(
        "dark",
        "\x1b[38;2;110;120;130m".into(),
        "\x1b[38;2;10;20;30m".into(),
    );
    assert_eq!(
        format!("{}x\x1b[39m\x1b[22m", palette.rest_prefix),
        "\x1b[1m\x1b[38;2;10;20;30mx\x1b[39m\x1b[22m"
    );
    let full = shimmer_prefix(blend_working_status_shimmer_rgb_color(
        palette.highlight,
        palette.base,
        0.9,
    ));
    assert_eq!(
        format!("{full}x\x1b[39m\x1b[22m"),
        "\x1b[1m\x1b[38;2;100;110;120mx\x1b[39m\x1b[22m"
    );
}

#[test]
fn shimmer_palette_changes_match_fresh_palette_for_every_frame() {
    let mut reused = WorkingStatusShimmer::default();
    let cases = [
        ("dark", "\x1b[38;2;102;102;102m", "\x1b[38;2;229;229;231m"),
        ("dark", "\x1b[38;2;80;90;100m", "\x1b[38;2;229;229;231m"),
        ("dark", "\x1b[38;2;80;90;100m", "\x1b[38;2;17;17;17m"),
        ("solarized-light", "\x1b[38;5;242m", "\x1b[38;5;252m"),
        ("solarized-dark", "\x1b[38;5;242m", "\x1b[38;5;252m"),
    ];
    let plain = |text: &str| text.to_owned();
    let mut previous = None;
    for (name, dim, text) in cases {
        let palette = reused.palette(name, dim.into(), text.into()).clone();
        let cached = move |value: &str, intensity: f64| {
            let prefix = if intensity == 0. {
                palette.rest_prefix.clone()
            } else {
                shimmer_prefix(blend_working_status_shimmer_rgb_color(
                    palette.highlight,
                    palette.base,
                    intensity * 0.9,
                ))
            };
            format!("{prefix}{value}\x1b[39m\x1b[22m")
        };
        // Reparse on every character, like the old upstream renderer.
        let reference = move |value: &str, intensity: f64| {
            let mut fresh = WorkingStatusShimmer::default();
            let palette = fresh.palette(name, dim.into(), text.into());
            let prefix = shimmer_prefix(blend_working_status_shimmer_rgb_color(
                palette.highlight,
                palette.base,
                intensity * 0.9,
            ));
            format!("{prefix}{value}\x1b[39m\x1b[22m")
        };
        let mut current = Vec::new();
        for elapsed in [0., 250., 1000., 1999., 4321.] {
            let frame = |shimmer: &ShimmerStyle| {
                format_working_status_message_frame(
                    "Running read: src/index.ts",
                    12.,
                    "esc",
                    elapsed,
                    &WorkingStatusTextFrameStyle {
                        base: &plain,
                        glow: &plain,
                        highlight: &plain,
                        shimmer: Some(shimmer),
                    },
                    &plain,
                )
            };
            let actual = frame(&cached);
            assert_eq!(actual, frame(&reference));
            current.push(actual);
        }
        if let Some(previous) = previous {
            assert_ne!(current, previous);
        }
        previous = Some(current);
    }
}

#[test]
fn shimmer_tracks_truecolor_and_256_color_mode_switches() {
    let mut reused = WorkingStatusShimmer::default();
    for mode in [
        ColorMode::Truecolor,
        ColorMode::Color256,
        ColorMode::Truecolor,
    ] {
        for name in ["dark", "light"] {
            let theme = Theme::builtin(name, mode).expect("theme");
            let actual = reused.frame_shimmer(&theme);
            let fresh = WorkingStatusShimmer::default().frame_shimmer(&theme);
            assert_eq!(actual.is_some(), mode == ColorMode::Truecolor);
            for intensity in [0., 0.1, 0.5, 1.] {
                assert_eq!(
                    actual.as_ref().map(|f| f("x", intensity)),
                    fresh.as_ref().map(|f| f("x", intensity))
                );
            }
        }
    }
}
