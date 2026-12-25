//! Port of senpi `packages/tui/src/mux.ts`.

use crate::process_env::{self, Env};

/// `isMultiplexerSession(env)`: tmux, GNU screen, zellij or herdr.
pub fn is_multiplexer_session_in(env: &Env) -> bool {
    [
        "TMUX",
        "TMUX_PANE",
        "STY",
        "ZELLIJ",
        "HERDR_PANE_ID",
        "HC_TERMINAL_ID",
    ]
    .iter()
    .any(|name| process_env::truthy(env, name))
        || env.get("HERDR_ENV").map(String::as_str) == Some("1")
}

/// `isMultiplexerSession()` against the current process environment.
pub fn is_multiplexer_session() -> bool {
    is_multiplexer_session_in(&process_env::current())
}

/// `shouldPreserveScrollbackOnResize(preserveMuxScrollback, platform)`: multiplexer sessions and
/// native Windows repaint only the viewport on resize (senpi#9402).
pub fn should_preserve_scrollback_on_resize(preserve_mux_scrollback: bool, platform: &str) -> bool {
    preserve_mux_scrollback || platform == "win32"
}

pub fn use_legacy_mux_render() -> bool {
    process_env::var("PI_TUI_LEGACY_MUX_RENDER").as_deref() == Some("1")
}

pub fn viewport_render_enabled() -> bool {
    process_env::var("PI_TUI_VIEWPORT_RENDER").as_deref() != Some("0")
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::process_env::with_overrides;

    const CLEAR: [(&str, Option<&str>); 9] = [
        ("TMUX", None),
        ("TMUX_PANE", None),
        ("STY", None),
        ("ZELLIJ", None),
        ("HERDR_PANE_ID", None),
        ("HC_TERMINAL_ID", None),
        ("HERDR_ENV", None),
        ("PI_TUI_LEGACY_MUX_RENDER", None),
        ("PI_TUI_VIEWPORT_RENDER", None),
    ];

    fn cleared<R>(f: impl FnOnce() -> R) -> R {
        with_overrides(&CLEAR, f)
    }

    #[test]
    fn returns_true_when_each_multiplexer_environment_variable_is_set_alone() {
        for key in [
            "TMUX",
            "TMUX_PANE",
            "STY",
            "ZELLIJ",
            "HERDR_PANE_ID",
            "HC_TERMINAL_ID",
        ] {
            cleared(|| {
                with_overrides(&[(key, Some("x"))], || {
                    assert!(is_multiplexer_session(), "{key}")
                })
            });
        }
        cleared(|| {
            with_overrides(&[("HERDR_ENV", Some("1"))], || {
                assert!(is_multiplexer_session(), "HERDR_ENV=1")
            })
        });
    }

    #[test]
    fn returns_false_when_multiplexer_environment_variables_are_unset() {
        cleared(|| assert!(!is_multiplexer_session()));
    }

    #[test]
    fn returns_false_for_empty_multiplexer_environment_strings_and_non_1_herdr_env() {
        cleared(|| {
            with_overrides(
                &[
                    ("TMUX", Some("")),
                    ("TMUX_PANE", Some("")),
                    ("STY", Some("")),
                    ("ZELLIJ", Some("")),
                    ("HERDR_PANE_ID", Some("")),
                    ("HC_TERMINAL_ID", Some("")),
                    ("HERDR_ENV", Some("0")),
                ],
                || assert!(!is_multiplexer_session()),
            );
        });
    }

    #[test]
    fn resize_preserves_scrollback_in_multiplexers_and_on_native_windows() {
        assert!(!should_preserve_scrollback_on_resize(false, "linux"));
        assert!(!should_preserve_scrollback_on_resize(false, "darwin"));
        assert!(should_preserve_scrollback_on_resize(false, "win32"));
        assert!(should_preserve_scrollback_on_resize(true, "linux"));
        assert!(should_preserve_scrollback_on_resize(true, "win32"));
    }

    #[test]
    fn reads_environment_variables_at_call_time_after_import() {
        cleared(|| {
            assert!(!is_multiplexer_session());
            with_overrides(&[("ZELLIJ", Some("0"))], || {
                assert!(is_multiplexer_session())
            });
            with_overrides(&[("ZELLIJ", Some(""))], || {
                assert!(!is_multiplexer_session())
            });
        });
    }

    #[test]
    fn returns_true_only_when_the_legacy_render_switch_is_exactly_1() {
        cleared(|| {
            with_overrides(&[("PI_TUI_LEGACY_MUX_RENDER", Some("1"))], || {
                assert!(use_legacy_mux_render())
            });
            for value in ["", "0", "true", "yes"] {
                with_overrides(&[("PI_TUI_LEGACY_MUX_RENDER", Some(value))], || {
                    assert!(!use_legacy_mux_render(), "{value}");
                });
            }
        });
    }

    #[test]
    fn defaults_to_enabled_when_the_viewport_render_switch_is_unset() {
        cleared(|| assert!(viewport_render_enabled()));
    }

    #[test]
    fn disables_only_when_the_viewport_render_switch_is_exactly_0() {
        cleared(|| {
            with_overrides(&[("PI_TUI_VIEWPORT_RENDER", Some("0"))], || {
                assert!(!viewport_render_enabled())
            });
            for value in ["1", "", "true", "yes"] {
                with_overrides(&[("PI_TUI_VIEWPORT_RENDER", Some(value))], || {
                    assert!(viewport_render_enabled(), "{value}");
                });
            }
        });
    }
}
