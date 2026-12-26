
use super::*;

fn kitty_env() -> ProbeEnv {
    ProbeEnv {
        term: Some("xterm-kitty".to_string()),
        term_program: Some("kitty".to_string()),
        multiplexer: None,
    }
}

fn ghostty_env() -> ProbeEnv {
    ProbeEnv {
        term: Some("xterm-ghostty".to_string()),
        term_program: Some("ghostty".to_string()),
        multiplexer: None,
    }
}

fn recording(caps: Capabilities, manage_colors: bool) -> Effects {
    let pixel_mode = PixelMode::resolve(GraphicsMode::Auto, &caps);
    Effects::new(
        Box::new(RecordingSink::default()),
        caps,
        pixel_mode,
        manage_colors,
    )
}

fn build_sequence(effect: &Effect, caps: &Capabilities) -> Option<String> {
    sequence_for(effect, caps, PixelMode::resolve(GraphicsMode::Auto, caps))
}

fn effects(emitter: &mut Effects) -> &[Effect] {
    emitter
        .recording_effects()
        .expect("test sink must be a RecordingSink")
}

const KITTY_REPLIES: &str = "\x1b[?2026;1$y\x1b[?1004;1$y\x1b[6;20;10t\x1b_Gi=31;OK\x1b\\";

#[test]
fn kitty_profile_reads_every_capability() {
    let caps = Capabilities::from_probe_replies(KITTY_REPLIES, kitty_env());
    assert!(caps.kitty_graphics);
    assert!(caps.unicode_placeholders);
    assert!(caps.graphics_animation);
    assert!(caps.shared_memory);
    assert!(caps.clipboard_paste);
    assert!(caps.synchronized_output);
    assert!(caps.progress_osc);
    assert!(caps.hyperlinks);
    assert!(caps.pointer_shapes);
    assert!(caps.text_sizing);
    assert!(caps.focus_reporting);
    assert_eq!(
        caps.cell_size,
        Some(CellSize {
            width: 10,
            height: 20
        })
    );
    assert!(caps.is_graphics_usable());
}

#[test]
fn ghostty_profile_enables_graphics_but_not_text_sizing() {
    let replies = "\x1b[?2026;1$y\x1b_Gi=31;OK\x1b\\\x1b[?1004;1$y";
    let caps = Capabilities::from_probe_replies(replies, ghostty_env());
    assert!(caps.kitty_graphics);
    assert!(caps.unicode_placeholders);
    assert!(caps.synchronized_output);
    assert!(!caps.text_sizing);
    assert!(caps.is_graphics_usable());
}

#[test]
fn tmux_profile_records_the_multiplexer_and_disables_pixels() {
    let env = ProbeEnv {
        term: Some("tmux-256color".to_string()),
        term_program: None,
        multiplexer: Some("tmux".to_string()),
    };
    let caps = Capabilities::from_probe_replies("\x1b[?2026;1$y", env);
    assert_eq!(caps.multiplexer.as_deref(), Some("tmux"));
    assert!(caps.synchronized_output);
    assert!(!caps.kitty_graphics);
    assert!(!caps.is_graphics_usable());
}

#[test]
fn unsupported_terminal_is_text_only() {
    let env = ProbeEnv {
        term: Some("xterm-256color".to_string()),
        term_program: None,
        multiplexer: None,
    };
    let caps = Capabilities::from_probe_replies("", env);
    assert_eq!(caps, Capabilities::text_only());
}

#[test]
fn malformed_replies_degrade_to_text_only() {
    let caps = Capabilities::from_probe_replies("garbage\x1b[?2026;x$y", kitty_env());
    assert_eq!(caps, Capabilities::text_only());
}

#[test]
fn timed_out_replies_degrade_to_text_only_even_on_kitty() {
    let caps = Capabilities::from_probe_replies("", kitty_env());
    assert_eq!(caps, Capabilities::text_only());
}

#[test]
fn explicitly_unsupported_decrqm_disables_sync() {
    let caps = Capabilities::from_probe_replies("\x1b[?2026;0$y", kitty_env());
    assert!(!caps.synchronized_output);
    // The explicit "not implemented" answer wins over the family default,
    // while the rest of the kitty profile still applies.
    assert!(caps.kitty_graphics);
}

#[test]
fn sequence_for_frames_synchronized_output_only_when_supported() {
    let caps = Capabilities {
        synchronized_output: true,
        ..Capabilities::default()
    };
    assert_eq!(
        build_sequence(&Effect::BeginSynchronizedOutput, &caps).as_deref(),
        Some("\x1b[?2026h")
    );
    assert_eq!(
        build_sequence(&Effect::EndSynchronizedOutput, &caps).as_deref(),
        Some("\x1b[?2026l")
    );
    assert_eq!(
        build_sequence(&Effect::BeginSynchronizedOutput, &Capabilities::text_only()),
        None
    );
}

#[test]
fn pixel_mode_resolves_graphics_policy_and_terminal_capability() {
    let capable = Capabilities {
        kitty_graphics: true,
        ..Capabilities::default()
    };
    assert!(PixelMode::resolve(GraphicsMode::Auto, &capable).is_active());
    assert!(
        !PixelMode::resolve(GraphicsMode::Off, &capable).is_active(),
        "graphics policy off wins even on a capable terminal"
    );
    assert!(
        !PixelMode::resolve(GraphicsMode::Auto, &Capabilities::text_only()).is_active(),
        "unusable capabilities stay text-only even when policy allows pixels"
    );
    let multiplexed = Capabilities {
        kitty_graphics: true,
        multiplexer: Some("tmux".to_string()),
        ..Capabilities::default()
    };
    assert!(
        !PixelMode::resolve(GraphicsMode::Auto, &multiplexed).is_active(),
        "a multiplexer makes the resolved mode text-only"
    );
}

#[test]
fn sequence_for_default_colors_sets_and_restores() {
    let caps = Capabilities::text_only();
    assert_eq!(
        build_sequence(
            &Effect::SetDefaultColor {
                slot: ColorSlot::Foreground,
                color: Rgb::new(1, 2, 3),
            },
            &caps,
        )
        .as_deref(),
        Some("\x1b]10;rgb:0101/0202/0303\x1b\\")
    );
    assert_eq!(
        build_sequence(
            &Effect::RestoreDefaultColor {
                slot: ColorSlot::Background,
                saved: None,
            },
            &caps,
        )
        .as_deref(),
        Some("\x1b]111\x07")
    );
}

#[test]
fn sequence_for_graphics_cleanup_requires_active_pixel_mode() {
    let text = Capabilities::text_only();
    let text_mode = PixelMode::resolve(GraphicsMode::Auto, &text);
    assert_eq!(
        sequence_for(&Effect::CleanupGraphics, &text, text_mode),
        None
    );
    let graphical = Capabilities {
        kitty_graphics: true,
        ..Capabilities::default()
    };
    let policy_off = PixelMode::resolve(GraphicsMode::Off, &graphical);
    assert_eq!(
        sequence_for(&Effect::CleanupGraphics, &graphical, policy_off),
        None
    );
    let active = PixelMode::resolve(GraphicsMode::Auto, &graphical);
    assert_eq!(
        sequence_for(&Effect::CleanupGraphics, &graphical, active).as_deref(),
        Some("\x1b_Ga=d,d=A\x1b\\")
    );
}

#[test]
fn resolved_pixel_mode_gates_graphics_escapes_even_on_a_capable_terminal() {
    let caps = Capabilities {
        kitty_graphics: true,
        ..Capabilities::default()
    };
    let mut policy_off = recording(caps.clone(), false);
    policy_off.set_pixel_mode(PixelMode::resolve(GraphicsMode::Off, &caps));
    policy_off.emit(Effect::Graphics(GraphicsEffect::Delete { id: 1 }));
    policy_off.cleanup();
    assert!(
        effects(&mut policy_off).is_empty(),
        "graphics-off policy writes no pixel escapes: {:?}",
        effects(&mut policy_off)
    );

    let text = Capabilities::text_only();
    let mut unusable = recording(text.clone(), false);
    unusable.set_pixel_mode(PixelMode::resolve(GraphicsMode::Auto, &text));
    unusable.emit(Effect::Graphics(GraphicsEffect::Delete { id: 2 }));
    unusable.cleanup();
    assert!(
        effects(&mut unusable).is_empty(),
        "unusable capabilities write no pixel escapes: {:?}",
        effects(&mut unusable)
    );

    let mut active = recording(caps.clone(), false);
    active.set_pixel_mode(PixelMode::resolve(GraphicsMode::Auto, &caps));
    active.emit(Effect::Graphics(GraphicsEffect::Delete { id: 3 }));
    assert!(matches!(
        effects(&mut active).last(),
        Some(Effect::Graphics(GraphicsEffect::Delete { id: 3 }))
    ));
}

#[test]
fn recording_sink_asserts_synchronized_framing() {
    let caps = Capabilities {
        synchronized_output: true,
        ..Capabilities::default()
    };
    let mut emitter = recording(caps, true);
    emitter.begin_frame();
    emitter.end_frame();
    assert_eq!(
        effects(&mut emitter),
        &[
            Effect::BeginSynchronizedOutput,
            Effect::EndSynchronizedOutput
        ]
    );
}

#[test]
fn synchronized_framing_is_skipped_when_unsupported() {
    let mut emitter = recording(Capabilities::text_only(), true);
    emitter.begin_frame();
    emitter.end_frame();
    assert!(effects(&mut emitter).is_empty());
}

#[test]
fn default_color_set_and_restore_are_recorded() {
    let mut emitter = recording(Capabilities::text_only(), true);
    emitter.set_default_color(
        ColorSlot::Foreground,
        Rgb::new(1, 2, 3),
        Some(Rgb::new(9, 8, 7)),
    );
    emitter.cleanup();

    assert_eq!(
        effects(&mut emitter),
        &[
            Effect::SetDefaultColor {
                slot: ColorSlot::Foreground,
                color: Rgb::new(1, 2, 3),
            },
            Effect::RestoreDefaultColor {
                slot: ColorSlot::Foreground,
                saved: Some(Rgb::new(9, 8, 7)),
            },
            // A text-only profile never writes the graphics delete-all
            // escape, even during cleanup.
        ]
    );
}

#[test]
fn cleanup_twice_is_safe_and_records_once() {
    let mut emitter = recording(Capabilities::text_only(), true);
    emitter.set_default_color(ColorSlot::Background, Rgb::new(4, 5, 6), None);
    emitter.cleanup();
    let after_first = effects(&mut emitter).len();
    emitter.cleanup();
    assert_eq!(effects(&mut emitter).len(), after_first);
}

#[test]
fn color_ownership_is_suppressed_when_manage_colors_is_false() {
    let mut emitter = recording(Capabilities::text_only(), false);
    emitter.set_default_color(ColorSlot::Foreground, Rgb::new(1, 2, 3), None);
    emitter.emit(Effect::SetCursorColor(Rgb::new(7, 7, 7)));
    emitter.emit(Effect::SetSelectionColors {
        fg: Rgb::new(1, 1, 1),
        bg: Rgb::new(2, 2, 2),
    });
    emitter.cleanup();

    assert!(
        effects(&mut emitter).iter().all(|effect| !matches!(
            effect,
            Effect::SetDefaultColor { .. }
                | Effect::RestoreDefaultColor { .. }
                | Effect::SetPaletteColor { .. }
                | Effect::RestorePaletteColor { .. }
                | Effect::SetCursorColor(_)
                | Effect::RestoreCursorColor(_)
                | Effect::SetSelectionColors { .. }
                | Effect::RestoreSelectionColors { .. }
        )),
        "{:?}",
        effects(&mut emitter)
    );
}

#[test]
fn palette_set_and_restore_use_the_captured_original() {
    let mut emitter = recording(Capabilities::text_only(), true);
    emitter.set_palette_color(0, Rgb::new(1, 2, 3), Some(Rgb::new(9, 9, 9)));
    emitter.set_palette_color(15, Rgb::new(4, 5, 6), None);
    emitter.cleanup();

    assert_eq!(
        effects(&mut emitter),
        &[
            Effect::SetPaletteColor {
                index: 0,
                color: Rgb::new(1, 2, 3),
            },
            Effect::SetPaletteColor {
                index: 15,
                color: Rgb::new(4, 5, 6),
            },
            Effect::RestorePaletteColor {
                index: 0,
                color: Some(Rgb::new(9, 9, 9)),
            },
            // No captured original means reset with OSC 104.
            Effect::RestorePaletteColor {
                index: 15,
                color: None,
            },
        ]
    );
}

#[test]
fn cursor_and_selection_set_and_restore_exactly() {
    let mut emitter = recording(Capabilities::text_only(), true);
    emitter.set_cursor_color(Rgb::new(0x2e, 0xe6, 0xf6), Some(Rgb::new(1, 2, 3)));
    emitter.set_selection_colors(
        Rgb::new(0x0a, 0x0d, 0x14),
        Rgb::new(0x2e, 0xe6, 0xf6),
        Some(Rgb::new(4, 5, 6)),
        Some(Rgb::new(7, 8, 9)),
    );
    emitter.cleanup();

    assert_eq!(
        effects(&mut emitter),
        &[
            Effect::SetCursorColor(Rgb::new(0x2e, 0xe6, 0xf6)),
            Effect::SetSelectionColors {
                fg: Rgb::new(0x0a, 0x0d, 0x14),
                bg: Rgb::new(0x2e, 0xe6, 0xf6),
            },
            Effect::RestoreCursorColor(Some(Rgb::new(1, 2, 3))),
            Effect::RestoreSelectionColors {
                fg: Some(Rgb::new(4, 5, 6)),
                bg: Some(Rgb::new(7, 8, 9)),
            },
        ]
    );
}

#[test]
fn palette_cursor_and_selection_are_suppressed_when_manage_colors_is_false() {
    let mut emitter = recording(Capabilities::text_only(), false);
    emitter.set_palette_color(4, Rgb::new(1, 2, 3), None);
    emitter.set_cursor_color(Rgb::new(7, 7, 7), None);
    emitter.set_selection_colors(Rgb::new(1, 1, 1), Rgb::new(2, 2, 2), None, None);
    emitter.cleanup();
    assert!(
        effects(&mut emitter).is_empty(),
        "text-only cleanup writes no escapes: {:?}",
        effects(&mut emitter)
    );
}

#[test]
fn probe_query_omits_graphics_when_the_policy_is_off() {
    let on = probe_query_sequence(true);
    assert!(on.contains("\x1b_Gi=31"), "{on:?}");
    let off = probe_query_sequence(false);
    assert!(!off.contains("\x1b_G"), "{off:?}");
    assert!(off.contains("\x1b[?2026$p"), "non-pixel probes still run");
    assert!(off.contains("\x1b[16t"), "cell size still probes");
}

#[test]
fn disabling_color_management_restores_owned_colors_immediately() {
    let mut emitter = recording(Capabilities::text_only(), true);
    emitter.set_default_color(
        ColorSlot::Foreground,
        Rgb::new(1, 2, 3),
        Some(Rgb::new(9, 8, 7)),
    );
    emitter.set_cursor_color(Rgb::new(7, 7, 7), None);
    emitter.set_manage_colors(false);
    let after_disable = effects(&mut emitter).to_vec();
    assert!(after_disable.iter().any(|effect| matches!(
        effect,
        Effect::RestoreDefaultColor {
            slot: ColorSlot::Foreground,
            saved: Some(_),
        }
    )));
    assert!(after_disable
        .iter()
        .any(|effect| matches!(effect, Effect::RestoreCursorColor(None))));

    // Future ownership is suppressed; cleanup does not restore twice.
    emitter.set_palette_color(1, Rgb::new(1, 1, 1), None);
    emitter.cleanup();
    assert_eq!(effects(&mut emitter), after_disable.as_slice());
}

#[test]
fn unsupported_effects_are_not_emitted() {
    let mut emitter = recording(Capabilities::text_only(), true);
    emitter.emit(Effect::SetProgress(ProgressState::Indeterminate));
    emitter.emit(Effect::SetPointerShape(PointerShape::Pointer));
    emitter.emit(Effect::SetFocusReporting(true));
    emitter.emit(Effect::Graphics(GraphicsEffect::Delete { id: 1 }));
    assert!(effects(&mut emitter).is_empty());
}

#[test]
fn kitty_graphics_reply_ok_and_error_are_distinguished() {
    assert_eq!(
        parse_kitty_graphics_reply("\x1b_Gi=31;OK\x1b\\"),
        Some(true)
    );
    assert_eq!(
        parse_kitty_graphics_reply("\x1b_Gi=31;EINVAL:bad query\x1b\\"),
        Some(false)
    );
    assert_eq!(parse_kitty_graphics_reply("no reply"), None);

    let ok = Capabilities::from_probe_replies("\x1b[?2026;1$y\x1b_Gi=31;OK\x1b\\", kitty_env());
    assert!(ok.kitty_graphics);
    let err =
        Capabilities::from_probe_replies("\x1b[?2026;1$y\x1b_Gi=31;ENOTSUP:no\x1b\\", kitty_env());
    assert!(!err.kitty_graphics, "an error reply disables pixels");
}

#[test]
fn cell_size_is_derived_from_pixel_and_cell_area_replies() {
    // CSI 14t -> 4;height;width pixels, CSI 18t -> 8;height;width cells.
    let caps = Capabilities::from_probe_replies(
        "\x1b[?2026;1$y\x1b_Gi=31;OK\x1b\\\x1b[4;400;800t\x1b[8;40;100t",
        kitty_env(),
    );
    assert_eq!(
        caps.cell_size,
        Some(CellSize {
            width: 8,
            height: 10
        })
    );

    // CSI 16t remains the direct fallback when the area reports are absent.
    let caps = Capabilities::from_probe_replies("\x1b[6;20;10t", kitty_env());
    assert_eq!(
        caps.cell_size,
        Some(CellSize {
            width: 10,
            height: 20
        })
    );
}

#[test]
fn kitty_clipboard_read_request_encodes_the_mime_list() {
    use base64::Engine as _;
    let caps = Capabilities {
        clipboard_paste: true,
        ..Capabilities::default()
    };
    let effect = Effect::ReadClipboard {
        mime_types: vec!["image/png".to_string(), "image/jpeg".to_string()],
    };
    let sequence = build_sequence(&effect, &caps).expect("clipboard read is supported");
    let encoded = base64::engine::general_purpose::STANDARD.encode(b"image/png image/jpeg");
    assert_eq!(sequence, format!("\x1b]5522;type=read;{encoded}\x1b\\"));

    let listing = Effect::ReadClipboard {
        mime_types: Vec::new(),
    };
    let encoded = base64::engine::general_purpose::STANDARD.encode(b".");
    assert_eq!(
        build_sequence(&listing, &caps).as_deref(),
        Some(format!("\x1b]5522;type=read;{encoded}\x1b\\").as_str())
    );
    assert_eq!(
        build_sequence(&effect, &Capabilities::text_only()),
        None,
        "text-only terminals never write a clipboard read"
    );
}

#[test]
fn hyperlink_sequences_are_capability_gated_and_reset_cleanly() {
    let caps = Capabilities {
        hyperlinks: true,
        ..Capabilities::default()
    };
    assert_eq!(
        build_sequence(
            &Effect::Hyperlink {
                url: "https://example.com/a".to_string()
            },
            &caps,
        )
        .as_deref(),
        Some("\x1b]8;;https://example.com/a\x1b\\")
    );
    assert_eq!(
        build_sequence(&Effect::ResetHyperlink, &caps).as_deref(),
        Some("\x1b]8;;\x1b\\")
    );
    let preview = Effect::HyperlinkPreview {
        url: "https://example.com/a".to_string(),
        label: "↗ example".to_string(),
        x: 2,
        y: 4,
    };
    let sequence = build_sequence(&preview, &caps).unwrap();
    assert!(sequence.starts_with("\x1b7\x1b[5;3H\x1b]8;;https://example.com/a\x1b\\"));
    assert!(sequence.ends_with("↗ example\x1b]8;;\x1b\\\x1b8"));

    assert_eq!(build_sequence(&preview, &Capabilities::text_only()), None);
}

#[test]
fn subagent_notifications_respect_focus_settings_and_rate_limit() {
    let caps = Capabilities {
        progress_osc: true,
        focus_reporting: true,
        ..Capabilities::default()
    };
    let now = Instant::now();

    let mut emitter = recording(caps.clone(), true);
    let mut chrome = TerminalChrome::new(true);
    assert!(
        !chrome.notify_subagent_finished("worker", false, &mut emitter, now),
        "unknown focus stays silent"
    );

    chrome.note_focus(false);
    assert!(
        !chrome.notify_subagent_finished("worker", false, &mut emitter, now),
        "success stays silent; only in-app toasts fire"
    );
    assert!(chrome.notify_subagent_finished("worker", true, &mut emitter, now));
    assert!(
        !chrome.notify_subagent_finished("worker", true, &mut emitter, now),
        "the shared rate limit suppresses a burst"
    );
    assert!(chrome.notify_subagent_finished(
        "worker",
        true,
        &mut emitter,
        now + CHROME_NOTIFICATION_INTERVAL
    ));
    let notifications: Vec<_> = effects(&mut emitter)
        .iter()
        .filter_map(|effect| match effect {
            Effect::Notify { title, body } => Some((title.clone(), body.clone())),
            _ => None,
        })
        .collect();
    assert_eq!(
        notifications,
        vec![
            ("brokk · worker".to_string(), "subagent failed".to_string()),
            ("brokk · worker".to_string(), "subagent failed".to_string()),
        ]
    );

    let mut disabled = TerminalChrome::new(false);
    disabled.note_focus(false);
    assert!(!disabled.notify_subagent_finished("worker", true, &mut emitter, now));
}

fn chrome_caps() -> Capabilities {
    Capabilities {
        progress_osc: true,
        focus_reporting: true,
        ..Capabilities::default()
    }
}

fn snapshot(tab: &str, state: ChromeState, notifications: bool) -> ChromeSnapshot {
    ChromeSnapshot {
        tab: tab.to_string(),
        state,
        notifications_enabled: notifications,
    }
}

fn recorded(emitter: &mut Effects) -> Vec<Effect> {
    effects(emitter).to_vec()
}

fn notifications(effects: &[Effect]) -> Vec<&Effect> {
    effects
        .iter()
        .filter(|effect| matches!(effect, Effect::Notify { .. }))
        .collect()
}

#[test]
fn sequence_for_title_progress_notify_and_focus() {
    let caps = chrome_caps();
    assert_eq!(
        build_sequence(&Effect::SetTitle("brokk · main".to_string()), &caps).as_deref(),
        Some("\x1b]0;brokk · main\x07")
    );
    assert_eq!(
        build_sequence(&Effect::SetProgress(ProgressState::Indeterminate), &caps).as_deref(),
        Some("\x1b]9;4;3\x07")
    );
    assert_eq!(
        build_sequence(&Effect::SetProgress(ProgressState::Error), &caps).as_deref(),
        Some("\x1b]9;4;2;0\x07")
    );
    assert_eq!(
        build_sequence(&Effect::SetProgress(ProgressState::Clear), &caps).as_deref(),
        Some("\x1b]9;4;0\x07")
    );
    assert_eq!(
        build_sequence(
            &Effect::Notify {
                title: "brokk · main".to_string(),
                body: "turn complete".to_string(),
            },
            &caps,
        )
        .as_deref(),
        Some("\x1b]9;brokk · main: turn complete\x07")
    );
    assert_eq!(
        build_sequence(&Effect::SetFocusReporting(true), &caps).as_deref(),
        Some("\x1b[?1004h")
    );
    assert_eq!(
        build_sequence(&Effect::SetFocusReporting(false), &caps).as_deref(),
        Some("\x1b[?1004l")
    );
}

#[test]
fn chrome_state_transitions_emit_distinct_titles_and_progress() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    let t0 = Instant::now();
    let at = |secs: u64| t0 + Duration::from_secs(secs);

    chrome.apply(&snapshot("main", ChromeState::Idle, true), &mut emitter, t0);

    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        at(1),
    );
    chrome.apply(
        &snapshot("main", ChromeState::BashRunning, true),
        &mut emitter,
        at(2),
    );
    chrome.apply(
        &snapshot("main", ChromeState::Done, true),
        &mut emitter,
        at(3),
    );
    chrome.apply(
        &snapshot("main", ChromeState::Idle, true),
        &mut emitter,
        at(4),
    );
    chrome.apply(
        &snapshot("main", ChromeState::Error, true),
        &mut emitter,
        at(5),
    );
    // Dismissing the error returns to idle and clears progress.
    chrome.apply(
        &snapshot("main", ChromeState::Idle, true),
        &mut emitter,
        at(6),
    );

    assert_eq!(
        recorded(&mut emitter),
        vec![
            Effect::SetTitle("brokk · main".to_string()),
            Effect::SetTitle("brokk · main · thinking".to_string()),
            Effect::SetProgress(ProgressState::Indeterminate),
            // Thinking -> bash-running only changes the title; progress
            // stays indeterminate.
            Effect::SetTitle("brokk · main · running".to_string()),
            Effect::SetTitle("brokk · main · done".to_string()),
            Effect::SetProgress(ProgressState::Clear),
            Effect::SetTitle("brokk · main".to_string()),
            Effect::SetTitle("brokk · main · error".to_string()),
            Effect::SetProgress(ProgressState::Error),
            Effect::SetTitle("brokk · main".to_string()),
            Effect::SetProgress(ProgressState::Clear),
        ]
    );
}

#[test]
fn interruption_clears_progress_and_changes_the_title() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    let t0 = Instant::now();

    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        t0,
    );
    chrome.apply(
        &snapshot("main", ChromeState::Interrupted, true),
        &mut emitter,
        t0 + Duration::from_secs(1),
    );

    let all = recorded(&mut emitter);
    assert!(all.contains(&Effect::SetTitle("brokk · main · interrupted".to_string())));
    assert_eq!(all.last(), Some(&Effect::SetProgress(ProgressState::Clear)));
    assert!(notifications(&all).is_empty());
}

#[test]
fn title_and_progress_are_not_re_emitted_for_streamed_tokens() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    let t0 = Instant::now();

    for frame in 0..20 {
        chrome.apply(
            &snapshot("main", ChromeState::Thinking, true),
            &mut emitter,
            t0 + Duration::from_millis(frame * 10),
        );
    }

    let all = recorded(&mut emitter);
    assert_eq!(
        all.iter()
            .filter(|effect| matches!(effect, Effect::SetTitle(_)))
            .count(),
        1
    );
    assert_eq!(
        all.iter()
            .filter(|effect| matches!(effect, Effect::SetProgress(_)))
            .count(),
        1
    );
}

#[test]
fn tab_changes_update_the_title_without_re_notifying() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    chrome.note_focus(false);
    let t0 = Instant::now();

    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        t0,
    );
    chrome.apply(
        &snapshot("deploy", ChromeState::Thinking, true),
        &mut emitter,
        t0 + Duration::from_secs(1),
    );

    let all = recorded(&mut emitter);
    assert!(all.contains(&Effect::SetTitle("brokk · deploy · thinking".to_string())));
    assert!(notifications(&all).is_empty());
}

#[test]
fn notifications_require_unfocused_terminal_and_enabled_config() {
    let t0 = Instant::now();
    let scenario = |focus: Option<bool>, enabled: bool| {
        let mut emitter = recording(chrome_caps(), true);
        let mut chrome = TerminalChrome::new(enabled);
        if let Some(focus) = focus {
            chrome.note_focus(focus);
        }
        chrome.apply(
            &snapshot("main", ChromeState::Thinking, enabled),
            &mut emitter,
            t0,
        );
        chrome.apply(
            &snapshot("main", ChromeState::Done, enabled),
            &mut emitter,
            t0 + Duration::from_secs(1),
        );
        recorded(&mut emitter)
    };

    // Unfocused + enabled: one completion notification.
    let all = scenario(Some(false), true);
    assert_eq!(
        notifications(&all),
        vec![&Effect::Notify {
            title: "brokk · main".to_string(),
            body: "turn complete".to_string(),
        }]
    );

    // Focused: no notification.
    assert!(notifications(&scenario(Some(true), true)).is_empty());
    // Unknown focus (unsupported or not reported yet): no notification.
    assert!(notifications(&scenario(None, true)).is_empty());
    // Disabled in config: no notification even when unfocused.
    assert!(notifications(&scenario(Some(false), false)).is_empty());
}

#[test]
fn failures_notify_when_unfocused_and_stay_rate_limited() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    chrome.note_focus(false);
    let t0 = Instant::now();

    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        t0,
    );
    chrome.apply(
        &snapshot("main", ChromeState::Error, true),
        &mut emitter,
        t0 + Duration::from_secs(1),
    );
    // A second failure inside the rate-limit window is suppressed.
    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        t0 + Duration::from_secs(2),
    );
    chrome.apply(
        &snapshot("main", ChromeState::Error, true),
        &mut emitter,
        t0 + Duration::from_secs(3),
    );

    let all = recorded(&mut emitter);
    let notifications = notifications(&all);
    assert_eq!(notifications.len(), 1);
    assert_eq!(
        notifications[0],
        &Effect::Notify {
            title: "brokk · main".to_string(),
            body: "turn failed".to_string(),
        }
    );
}

#[test]
fn duplicate_completion_notifications_are_suppressed() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    chrome.note_focus(false);
    let t0 = Instant::now();

    for (secs, state) in [
        (0, ChromeState::Thinking),
        (1, ChromeState::Done),
        (2, ChromeState::Thinking),
        (3, ChromeState::Done),
    ] {
        chrome.apply(
            &snapshot("main", state, true),
            &mut emitter,
            t0 + Duration::from_secs(secs),
        );
    }

    let all = recorded(&mut emitter);
    assert_eq!(notifications(&all).len(), 1);
}

#[test]
fn progress_updates_are_rate_limited_and_flushed_on_tick() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    let t0 = Instant::now();

    chrome.apply(&snapshot("main", ChromeState::Idle, true), &mut emitter, t0);
    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        t0 + Duration::from_millis(10),
    );
    assert!(recorded(&mut emitter).contains(&Effect::SetProgress(ProgressState::Indeterminate)));

    // Completion arrives inside the rate-limit window: the clear is held
    // back, then flushed on a later tick.
    chrome.apply(
        &snapshot("main", ChromeState::Done, true),
        &mut emitter,
        t0 + Duration::from_millis(20),
    );
    assert!(!recorded(&mut emitter)
        .iter()
        .rev()
        .any(|effect| matches!(effect, Effect::SetProgress(ProgressState::Clear))));

    chrome.tick(&mut emitter, t0 + Duration::from_millis(30));
    assert!(!recorded(&mut emitter)
        .iter()
        .rev()
        .any(|effect| matches!(effect, Effect::SetProgress(ProgressState::Clear))));

    chrome.tick(&mut emitter, t0 + Duration::from_millis(200));
    assert_eq!(
        recorded(&mut emitter).last(),
        Some(&Effect::SetProgress(ProgressState::Clear))
    );
}

#[test]
fn cleanup_clears_progress_and_disables_focus_reporting_once() {
    let mut emitter = recording(chrome_caps(), true);
    let mut chrome = TerminalChrome::new(true);
    chrome.enable_focus_reporting(&mut emitter);
    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        Instant::now(),
    );

    emitter.cleanup();
    let first = recorded(&mut emitter);
    assert!(first.contains(&Effect::SetProgress(ProgressState::Clear)));
    assert!(first.contains(&Effect::SetFocusReporting(false)));

    emitter.cleanup();
    assert_eq!(recorded(&mut emitter).len(), first.len());
}

#[test]
fn unsupported_chrome_degrades_silently() {
    let mut emitter = recording(Capabilities::text_only(), true);
    let mut chrome = TerminalChrome::new(true);
    chrome.enable_focus_reporting(&mut emitter);
    chrome.apply(
        &snapshot("main", ChromeState::Thinking, true),
        &mut emitter,
        Instant::now(),
    );

    let all = recorded(&mut emitter);
    // Title has no capability gate; progress and focus reporting do.
    assert_eq!(
        all,
        vec![Effect::SetTitle("brokk · main · thinking".to_string())]
    );
}
