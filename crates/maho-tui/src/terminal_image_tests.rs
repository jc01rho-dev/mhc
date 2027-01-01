use super::*;

#[test]
fn image_lines_are_detected_at_the_start_and_inline() {
    assert!(is_image_line("\x1b_Ga=T;data\x1b\\"));
    assert!(is_image_line("\x1b]1337;File=inline=1:data\x07"));
    assert!(is_image_line("\x1b[3A\x1b_Ga=T;data\x1b\\"));
    assert!(!is_image_line("plain text"));
}

#[test]
fn image_rows_use_the_default_cell_size_when_none_is_given() {
    let image = ImageDimensions {
        width_px: 90,
        height_px: 180,
    };
    assert_eq!(calculate_image_rows(image, 10.0, None), 10);
    assert_eq!(
        calculate_image_rows(
            image,
            10.0,
            Some(CellDimensions {
                width_px: 9,
                height_px: 9
            })
        ),
        20
    );
}

#[test]
fn windows_paths_become_file_urls() {
    for (path, url) in [
        (r"C:\Users\me\a.rs", "file:///C:/Users/me/a.rs"),
        ("C:/Users/me/a.rs", "file:///C:/Users/me/a.rs"),
        (r"D:\my files\a.rs", "file:///D:/my%20files/a.rs"),
        (r"C:\한\a.rs", "file:///C:/%ED%95%9C/a.rs"),
        (r"C:\c#\100%.txt", "file:///C:/c%23/100%25.txt"),
        (r"\\?\C:\deep\a.rs", "file:///C:/deep/a.rs"),
        (r"\\server\share\a b.rs", "file://server/share/a%20b.rs"),
        (r"\\?\UNC\server\share\a.rs", "file://server/share/a.rs"),
        (r"\rooted\a.rs", "file:///rooted/a.rs"),
    ] {
        assert_eq!(encode_file_url(&windows_url_path(path)), url, "{path}");
    }
}

#[test]
fn unix_paths_keep_a_backslash_as_part_of_the_name() {
    for (path, url) in [
        ("/home/me/a.rs", "file:///home/me/a.rs"),
        ("/tmp/a b#1?.rs", "file:///tmp/a%20b%231%3F.rs"),
        (r"/tmp/a\b.rs", "file:///tmp/a%5Cb.rs"),
        ("/tmp/한", "file:///tmp/%ED%95%9C"),
    ] {
        assert_eq!(encode_file_url(path), url, "{path}");
    }
}

#[test]
fn file_urls_follow_the_path_rules_of_this_system() {
    let (path, url) = if cfg!(windows) {
        (r"C:\dir\a.rs", "file:///C:/dir/a.rs")
    } else {
        (r"/dir/a\b.rs", "file:///dir/a%5Cb.rs")
    };
    assert_eq!(path_to_file_url(path), url);
}

// VS Code terminal without TERM_PROGRAM (#2826)
const REMOTE_WSL_VS_CODE: [(&str, &str); 3] = [
    ("TERM", "xterm-256color"),
    ("VSCODE_IPC_HOOK_CLI", "/run/user/1000/vscode-ipc-1.sock"),
    ("VSCODE_GIT_IPC_HANDLE", "/run/user/1000/vscode-git-1.sock"),
];

fn no_tmux_hyperlinks() -> bool {
    false
}

fn vs_code_env(extra: &[(&'static str, &'static str)]) -> Env {
    let mut pairs: Vec<(&str, &str)> = REMOTE_WSL_VS_CODE.to_vec();
    for (key, value) in extra {
        pairs.retain(|(k, _)| k != key);
        pairs.push((key, value));
    }
    crate::process_env::env_from(&pairs)
}

fn detect(env: &Env) -> DetectedTerminalCapabilities {
    detect_capabilities_in(env, "linux", no_tmux_hyperlinks)
}

#[test]
fn rex_terminal_gets_kitty_images_from_its_program_or_term_name() {
    for pairs in [
        &[("TERM_PROGRAM", "rex"), ("TERM", "xterm-256color")][..],
        &[("TERM", "xterm-rex")][..],
        &[("TERM", "xterm-rex-256color")][..],
    ] {
        let caps = detect(&crate::process_env::env_from(pairs));
        assert_eq!(caps.images, Some(ImageProtocol::Kitty), "{pairs:?}");
        assert!(caps.true_color, "{pairs:?}");
        assert!(caps.hyperlinks, "{pairs:?}");
    }
    for pairs in [
        &[
            ("REX_SESSION", "session:1"),
            ("REX_BLOCK", "block:2"),
            ("TERM", "xterm-256color"),
        ][..],
        &[("TERM", "xterm-terex")][..],
        // A screen session inside Rex is not Rex, matching the capabilities detector.
        &[("TERM_PROGRAM", "rex"), ("TERM", "screen-256color")][..],
    ] {
        assert_eq!(
            detect(&crate::process_env::env_from(pairs)).images,
            None,
            "{pairs:?}"
        );
    }
}

#[test]
fn old_windows_wezterm_drops_images_and_new_builds_keep_them() {
    let wezterm = |version: &str| {
        crate::process_env::env_from(&[
            ("TERM_PROGRAM", "WezTerm"),
            ("TERM_PROGRAM_VERSION", version),
        ])
    };
    let old = wezterm("20240203-110809-5046fc22");
    assert_eq!(
        detect_capabilities_in(&old, "win32", no_tmux_hyperlinks).images,
        None
    );
    let new = wezterm("20250208-160106-4accc376");
    assert_eq!(
        detect_capabilities_in(&new, "win32", no_tmux_hyperlinks).images,
        Some(ImageProtocol::Kitty)
    );
    // The ConPTY defect is Windows-only, so the same old build keeps images elsewhere.
    assert_eq!(detect(&old).images, Some(ImageProtocol::Kitty));
}

#[test]
fn vs_code_environment_without_term_program_turns_hyperlinks_on() {
    assert!(detect(&vs_code_env(&[])).hyperlinks);
}

#[test]
fn the_git_extension_handle_alone_is_not_the_vs_code_terminal() {
    let env = crate::process_env::env_from(&[
        ("TERM", "xterm-256color"),
        ("VSCODE_GIT_IPC_HANDLE", "/run/user/1000/vscode-git-1.sock"),
    ]);
    assert!(!detect(&env).hyperlinks);
}

#[test]
fn plain_xterm_without_vs_code_keeps_hyperlinks_off() {
    let env = crate::process_env::env_from(&[("TERM", "xterm-256color")]);
    assert!(!detect(&env).hyperlinks);
}

#[test]
fn pi_hyperlinks_zero_switches_them_off_even_in_vs_code() {
    assert!(!detect(&vs_code_env(&[("PI_HYPERLINKS", "0")])).hyperlinks);
}

#[test]
fn another_terminal_with_term_program_wins_over_the_vs_code_marker() {
    assert!(!detect(&vs_code_env(&[("TERM_PROGRAM", "someterm")])).hyperlinks);
}

#[test]
fn screen_inside_vs_code_keeps_hyperlinks_off() {
    assert!(!detect(&vs_code_env(&[("TERM", "screen-256color")])).hyperlinks);
    assert!(
        !detect(&vs_code_env(&[
            ("TERM", "screen-256color"),
            ("TERM_PROGRAM", "vscode")
        ]))
        .hyperlinks
    );
}

#[test]
fn jetbrains_wins_over_the_inherited_vs_code_marker() {
    assert!(!detect(&vs_code_env(&[("TERMINAL_EMULATOR", "JetBrains-JediTerm")])).hyperlinks);
}

#[test]
fn herdr_pane_started_from_vs_code_keeps_the_probe() {
    let env = crate::process_env::env_from(&[
        ("HERDR_ENV", "1"),
        ("TERM", "xterm-256color"),
        ("VSCODE_IPC_HOOK_CLI", "/run/user/1000/vscode-ipc-1.sock"),
    ]);
    let caps = detect(&env);
    assert!(!caps.hyperlinks);
    if caps.images.is_none() {
        assert_eq!(caps.image_probe, Some(ImageProbe::Kitty));
    }
}

#[test]
fn hyperlink_leaves_oversized_targets_as_plain_text_at_the_js_string_length_boundary() {
    let at_limit = "a".repeat(8192);
    let linked = hyperlink("label", &at_limit);
    assert!(linked.starts_with("\x1b]8;;"));
    assert_eq!(
        linked,
        format!("\x1b]8;;{at_limit}\x1b\\label\x1b]8;;\x1b\\")
    );
    let over_limit = "a".repeat(8193);
    assert_eq!(hyperlink("label", &over_limit), "label");
    // JS `.length` counts UTF-16 units: 4097 astral characters are 8194 units.
    let astral = "\u{1f600}".repeat(4097);
    assert_eq!(hyperlink("label", &astral), "label");
    // 4096 astral characters are exactly 8192 units, so they stay linked.
    let astral_at_limit = "\u{1f600}".repeat(4096);
    assert!(hyperlink("label", &astral_at_limit).starts_with("\x1b]8;;"));
}

#[test]
fn allocate_image_id_stays_in_the_positive_signed_32_bit_range() {
    for _ in 0..256 {
        let id = allocate_image_id();
        assert!(id >= 1);
        assert!(id <= 0x7fff_ffff);
    }
}

fn tmux_ready_state(rgb: bool) -> crate::tmux_image_probe::TmuxImageState {
    use crate::terminal_capabilities::CellDimensions;
    crate::tmux_image_probe::TmuxImageState::Detected {
        base: crate::tmux_image_probe::TmuxBaseState {
            support_tier: crate::tmux_image_probe::TmuxSupportTier::OnAndAll,
            allow_passthrough: crate::tmux_image_probe::TmuxAllowPassthrough::On,
            focus_events: true,
            pane_active: true,
            window_active: true,
            visible: true,
            client_count: 1,
            client_termname: "xterm-kitty".to_string(),
            nested: false,
            hyperlinks: false,
            rgb,
            cell_dimensions: Some(CellDimensions {
                width_px: 9,
                height_px: 18,
            }),
        },
        version: "3.7b".to_string(),
    }
}

#[test]
fn tmux_placeholder_images_require_rgb_and_an_allowing_regular_screen() {
    let env = crate::process_env::env_from(&[("TMUX", "1"), ("TERM", "xterm-256color")]);
    let detected = |allow_placeholders: bool, rgb: bool| {
        let state = tmux_ready_state(rgb);
        detect_capabilities_from_environment(&env, "linux", &|| false, allow_placeholders, &|| {
            state.clone()
        })
    };

    // Detection reports the pane's cell size instead of writing the process-wide value; only the
    // caller applies it.
    let before = get_cell_dimensions();
    let enabled = detected(true, true);
    assert_eq!(enabled.images, Some(ImageProtocol::Kitty));
    assert_eq!(enabled.tmux_passthrough, Some(true));
    assert_eq!(enabled.kitty_unicode_placeholders, Some(true));
    assert_eq!(
        enabled.cell_dimensions,
        Some(CellDimensions {
            width_px: 9,
            height_px: 18,
        })
    );
    assert_eq!(get_cell_dimensions(), before);

    let quantized = detected(true, false);
    assert_eq!(quantized.images, None);
    assert_eq!(quantized.tmux_passthrough, None);
    assert_eq!(quantized.kitty_unicode_placeholders, None);

    let alt_screen = detected(false, true);
    assert_eq!(alt_screen.images, None);
    assert_eq!(alt_screen.tmux_passthrough, None);
    assert_eq!(alt_screen.kitty_unicode_placeholders, None);
}

#[test]
fn regular_image_guard_keeps_explicit_capabilities_when_released() {
    let _guard_lock = REGULAR_IMAGE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let explicit = TerminalCapabilities {
        images: Some(ImageProtocol::Kitty),
        true_color: true,
        hyperlinks: false,
        tmux_passthrough: false,
        kitty_unicode_placeholders: false,
        image_probe: None,
    };
    reset_capabilities_cache();
    set_capabilities(explicit);
    {
        let outer = activate_regular_images();
        {
            let inner = activate_regular_images();
            drop(inner);
        }
        drop(outer);
    }
    assert_eq!(get_capabilities(), explicit);
    reset_capabilities_cache();
}

static REGULAR_IMAGE_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn virtual_kitty_placements_are_not_treated_as_deletable_image_rows() {
    let virtual_line = "\x1b_Ga=T,f=100,q=2,U=1,r=2,i=77;AAAA\x1b\\";
    assert!(
        crate::image_stub::extract_kitty_image_ids(virtual_line).is_empty(),
        "a U=1 upload backs text cells and must not be deleted"
    );
    assert_eq!(crate::image_stub::extract_kitty_image_rows(virtual_line), 1);
    let regular_line = "\x1b_Ga=T,f=100,q=2,r=2,i=77;AAAA\x1b\\";
    assert_eq!(
        crate::image_stub::extract_kitty_image_ids(regular_line),
        vec![77]
    );
    assert_eq!(crate::image_stub::extract_kitty_image_rows(regular_line), 2);
}

fn passthrough_caps() -> TerminalCapabilities {
    TerminalCapabilities {
        images: Some(ImageProtocol::Kitty),
        true_color: true,
        hyperlinks: false,
        tmux_passthrough: true,
        kitty_unicode_placeholders: false,
        image_probe: None,
    }
}

#[test]
fn deleting_every_kitty_placement_wraps_the_command_for_tmux_passthrough() {
    let direct = TerminalCapabilities {
        tmux_passthrough: false,
        ..passthrough_caps()
    };
    let bare = with_capabilities(direct, delete_all_kitty_placements);
    let wrapped = with_capabilities(passthrough_caps(), delete_all_kitty_placements);
    assert_eq!(bare, "\x1b_Ga=d,d=a,q=2\x1b\\");
    assert_eq!(wrapped, wrap_tmux_passthrough(&bare));
}

#[test]
fn a_multi_chunk_kitty_transfer_wrapped_for_tmux_ends_at_its_last_chunk() {
    let first = "\x1bPtmux;\x1b\x1b_Ga=T,f=100,q=2,C=1,r=2,c=4,i=69691,m=1;AAAA\x1b\x1b\\\x1b\\";
    let second = "\x1bPtmux;\x1b\x1b_Gm=0;BBBB\x1b\x1b\\\x1b\\";
    let line = format!("ab{first}{second}cd");
    let transfer = get_kitty_transmission(&line).expect("wrapped transfer");
    assert!(transfer.wrapped);
    assert_eq!(transfer.start, 2);
    assert_eq!(
        transfer.end,
        2 + first.len() + second.len(),
        "the transfer stops at the last chunk, before the trailing text"
    );
    assert_eq!(transfer.controls, "a=T,f=100,q=2,C=1,r=2,c=4,i=69691,m=1");
}

#[test]
fn a_multi_chunk_kitty_placement_wrapped_for_tmux_keeps_its_wrapped_sequence() {
    register_kitty_image_metadata(KittyImageMetadata {
        image_id: 69692,
        columns: 4,
        rows: 2,
        width_px: 36,
        height_px: 36,
    });
    let first = "\x1bPtmux;\x1b\x1b_Ga=T,f=100,q=2,C=1,r=2,c=4,i=69692,m=1;AAAA\x1b\x1b\\\x1b\\";
    let second = "\x1bPtmux;\x1b\x1b_Gm=0;BBBB\x1b\x1b\\\x1b\\";
    let line = format!("ab{first}{second}cd");
    let placement = get_kitty_image_placement(&line).expect("placement");
    assert_eq!(placement.image_id, 69692);
    assert_eq!(
        placement.transmission_bytes,
        (first.len() + second.len()) as u64
    );
    let command = "\x1b_Ga=p,q=2,C=1,r=2,c=4,i=69692\x1b\\";
    assert_eq!(placement.sequence, wrap_tmux_passthrough(command));
    assert_eq!(
        placement.replacement_line,
        format!("ab{}cd", placement.sequence)
    );
}

#[test]
fn native_kitty_placeholders_follow_term_program_version_and_term_program() {
    let _guard_lock = REGULAR_IMAGE_TEST_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _regular = activate_regular_images();
    let kitty = |extra: &[(&'static str, &'static str)]| {
        let mut pairs = vec![("TERM_PROGRAM", "kitty"), ("TERM", "xterm-kitty")];
        pairs.extend_from_slice(extra);
        detect(&crate::process_env::env_from(&pairs)).kitty_unicode_placeholders
    };
    assert_eq!(kitty(&[]), Some(true), "no version is treated as current");
    assert_eq!(kitty(&[("TERM_PROGRAM_VERSION", "0.27.1")]), None);
    assert_eq!(kitty(&[("TERM_PROGRAM_VERSION", "0.28.0")]), Some(true));
    // Only a native Kitty session gets placeholders; another terminal that exports the id does not.
    let inherited = crate::process_env::env_from(&[
        ("KITTY_WINDOW_ID", "1"),
        ("TERM", "xterm-256color"),
        ("TERM_PROGRAM", "iTerm.app"),
    ]);
    let caps = detect(&inherited);
    assert_eq!(caps.images, Some(ImageProtocol::Kitty));
    assert_eq!(caps.kitty_unicode_placeholders, None);
}

/// senpi 896876b0e5: a PNG's dimensions come from its header alone, so a screenshot's whole base64 is never
/// decoded for them.
#[test]
fn png_dimensions_are_read_from_the_header_alone() {
    // PNG signature, IHDR length and type, 1280x720, bit depth, color type and compression (27 bytes, no padding).
    let header = "iVBORw0KGgoAAAANSUhEUgAABQAAAALQCAYA";
    assert_eq!(
        get_png_dimensions(&format!("{header}{}", "A".repeat(4 * 1024 * 1024))),
        Some(ImageDimensions {
            width_px: 1280,
            height_px: 720
        })
    );
    assert_eq!(
        get_png_dimensions("iVBORw0KGgo="),
        None,
        "a header shorter than 24 bytes names no size"
    );
}
