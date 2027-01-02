use super::*;
use crate::tui::selection::{selected_text, Position};
use ratatui::style::Color;

fn tab_id() -> crate::tui::TabId {
    AgentTab::new("tab", "role").id
}

fn hit(rect: Rect, priority: u8, z: u8, action: HitboxAction) -> Hitbox {
    Hitbox {
        rect,
        action,
        priority,
        z,
    }
}

/// Only machine/event blocks paint a named badge; conversation turns carry
/// no speaker banner, and event voices stay distinct.
#[test]
fn event_blocks_paint_badges_and_conversation_turns_stay_unmarked() {
    let events = [
        (BlockKind::Tool, "⌘ BASH"),
        (BlockKind::Notice, "• NOTICE"),
        (BlockKind::Skill, "✦ SKILL"),
    ];
    let mut hues = std::collections::HashSet::new();
    for (kind, heading) in events {
        let speaker = Speaker::event(kind, "something went wrong").expect("event badge");
        assert_eq!(
            format!("{} {}", speaker.marker, speaker.label),
            heading,
            "{kind:?} must be headed {heading}"
        );
        hues.insert(speaker.style.fg.unwrap());
    }
    // An unclassified failure keeps its own voice rather than borrowing
    // one of the others.
    let failure = Speaker::event(BlockKind::Error, "something went wrong").expect("error badge");
    assert_eq!(format!("{} {}", failure.marker, failure.label), "✖ ERROR");
    hues.insert(failure.style.fg.unwrap());
    assert!(
        hues.len() >= 4,
        "event voices should stay distinct: {hues:?}"
    );

    for kind in [BlockKind::User, BlockKind::Assistant, BlockKind::Welcome] {
        assert!(
            Speaker::event(kind, "x").is_none(),
            "{kind:?} must not carry a speaker badge"
        );
    }
}

/// A user prompt is a quiet surface, not a speaker banner: its glyph and
/// padding are chrome, so a drag copies the prompt words alone.
#[test]
fn user_prompt_strip_copies_words_without_glyph_or_padding() {
    let mut artifact = TranscriptArtifact::default();
    append_block_rows(&mut artifact, BlockKind::User, "fix the tests", 80);

    let row = &artifact.rows[0];
    assert_eq!(row.text, "fix the tests");
    assert_eq!(row.spans[0].content.as_ref(), "❯ ");
    assert_eq!(row.spans[0].style.fg, Some(theme::USER));
    let rendered: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
    assert_eq!(rendered.width(), 80);
    assert!(
        row.spans
            .iter()
            .all(|span| span.style.bg == Some(theme::ELEVATED)),
        "the whole strip shares the prompt surface"
    );
}

#[test]
fn assistant_answer_starts_directly_with_markdown_and_events_use_compact_badges() {
    let mut artifact = TranscriptArtifact::default();
    append_block_rows(&mut artifact, BlockKind::Assistant, "Done.", 80);
    assert_eq!(artifact.rows[0].text, "Done.");
    assert_eq!(artifact.rows.len(), 2, "body plus the trailing blank only");

    let mut notices = TranscriptArtifact::default();
    append_block_rows(&mut notices, BlockKind::Notice, "heads up", 80);
    assert_eq!(notices.rows[0].text, "• NOTICE");
    assert!(!notices.rows[0].text.contains('─'));
    assert_eq!(notices.rows[1].text, "heads up");
    assert!(notices.rows[1].spans[0].content.starts_with('│'));
}

#[test]
fn row_text_is_exactly_the_concatenated_spans() {
    let row = TranscriptRow::from_spans(vec![
        Span::styled("▸ ", theme::accent_bold()),
        Span::styled("hello world", theme::text()),
    ]);
    assert_eq!(row.text, "▸ hello world");
    assert_eq!(
        row.spans
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>(),
        row.text
    );
}

#[test]
fn welcome_artifact_plain_rows_match_their_spans() {
    let artifact = welcome_rows(80, 30, "/tmp/work", "bubblewrap");
    assert!(!artifact.rows.is_empty());
    for row in &artifact.rows {
        let from_spans: String = row.spans.iter().map(|span| span.content.as_ref()).collect();
        assert_eq!(row.text, from_spans);
    }
}

#[test]
fn welcome_wordmark_is_a_vertical_accent_to_context_gradient() {
    let artifact = welcome_rows(80, 30, "/tmp/work", "bubblewrap");
    let colors: Vec<Color> = artifact
        .rows
        .iter()
        .filter(|row| row.text.contains('█'))
        .filter_map(|row| row.spans.iter().find(|span| span.content.contains('█')))
        .filter_map(|span| span.style.fg)
        .collect();
    assert_eq!(colors.len(), 5, "one lit row per wordmark line");
    assert_eq!(colors.first(), Some(&theme::ACCENT));
    assert_eq!(colors.last(), Some(&theme::CONTEXT));
    assert!(
        colors.windows(2).all(|pair| pair[0] != pair[1]),
        "each wordmark row takes a distinct ramp step: {colors:?}"
    );
}

#[test]
fn registry_prefers_overlays_then_controls_then_transcript() {
    let area = Rect::new(0, 0, 40, 20);
    let rect = Rect::new(2, 3, 5, 1);
    let mut registry = InteractionRegistry::new();
    let tab = tab_id();
    registry.begin_frame(area);
    registry.push(hit(
        rect,
        PRIORITY_TRANSCRIPT,
        9,
        HitboxAction::Expand { key: "code".into() },
    ));
    registry.push(hit(
        rect,
        PRIORITY_CONTROL,
        1,
        HitboxAction::ActivateTab(tab),
    ));
    registry.push(hit(
        rect,
        PRIORITY_OVERLAY,
        0,
        HitboxAction::FocusToast(crate::tui::mission::ToastId(0)),
    ));

    assert_eq!(registry.hit(3, 3).unwrap().priority, PRIORITY_OVERLAY);

    registry.hitboxes.retain(|h| h.priority != PRIORITY_OVERLAY);
    assert_eq!(
        registry.hit(3, 3).unwrap().action,
        HitboxAction::ActivateTab(tab)
    );

    registry.hitboxes.retain(|h| h.priority != PRIORITY_CONTROL);
    assert_eq!(
        registry.hit(3, 3).unwrap().action,
        HitboxAction::Expand { key: "code".into() }
    );

    assert!(registry.hit(20, 10).is_none());
}

#[test]
fn registry_breaks_priority_ties_by_z_then_insertion() {
    let area = Rect::new(0, 0, 20, 10);
    let rect = Rect::new(1, 1, 3, 1);
    let mut registry = InteractionRegistry::new();
    let first = tab_id();
    let second = tab_id();
    let third = tab_id();
    registry.begin_frame(area);
    registry.push(hit(
        rect,
        PRIORITY_CONTROL,
        1,
        HitboxAction::ActivateTab(first),
    ));
    registry.push(hit(
        rect,
        PRIORITY_CONTROL,
        2,
        HitboxAction::ActivateTab(second),
    ));
    registry.push(hit(
        rect,
        PRIORITY_CONTROL,
        2,
        HitboxAction::ActivateTab(third),
    ));
    assert_eq!(
        registry.hit(2, 1).unwrap().action,
        HitboxAction::ActivateTab(third)
    );
}

#[test]
fn stale_hitboxes_are_dropped_when_the_frame_resizes() {
    let mut registry = InteractionRegistry::new();
    let tab = tab_id();
    registry.begin_frame(Rect::new(0, 0, 40, 20));
    registry.push(hit(
        Rect::new(0, 0, 40, 20),
        PRIORITY_CONTROL,
        0,
        HitboxAction::ActivateTab(tab),
    ));
    assert!(registry.hit(5, 5).is_some());

    // A resize before the next frame drops last frame's controls.
    registry.begin_frame(Rect::new(0, 0, 10, 4));
    assert!(registry.hitboxes.is_empty());
    assert!(registry.hit(5, 5).is_none());

    // A position outside the current frame never hits, even if a hitbox
    // somehow survived.
    registry.push(hit(
        Rect::new(0, 0, 80, 40),
        PRIORITY_CONTROL,
        0,
        HitboxAction::ActivateTab(tab),
    ));
    assert!(registry.hit(20, 10).is_none());
}

fn assistant_tab(body: &str) -> AgentTab {
    let mut tab = AgentTab::new("main", "main");
    tab.session_mut()
        .push_block(BlockKind::Assistant, body.to_string());
    tab
}

#[test]
fn code_card_hitbox_copies_exact_code_and_rows_stay_plain() {
    let code = "fn main() {\n    println!(\"hi\");\n}";
    let tab = assistant_tab(&format!("```rust title=src/main.rs\n{code}\n```\n"));
    let artifact = build_transcript_rows(&tab, 80);

    let copy = artifact
        .hitboxes
        .iter()
        .find_map(|hitbox| match &hitbox.action {
            HitboxAction::Copy(text) => Some((hitbox, text)),
            _ => None,
        })
        .expect("code card copy hitbox");
    assert_eq!(copy.1, code);
    assert_eq!(copy.0.priority, PRIORITY_TRANSCRIPT);
    assert!(copy.0.rect.width > 0);

    let visible = artifact.plain_rows().join("\n");
    assert!(visible.contains("rust"), "{visible}");
    assert!(visible.contains("src/main.rs"), "{visible}");
    assert!(visible.contains("3 lines"), "{visible}");
    assert!(!visible.contains('\u{1b}'), "escape sequence in rows");
    for row in &artifact.rows {
        assert!(row.links.is_empty(), "code rows must not carry links");
    }
}

#[test]
fn assistant_markdown_links_produce_open_link_hitboxes_without_leaking_targets() {
    let tab = assistant_tab("Read [the docs](https://example.com/secret) now.");
    let artifact = build_transcript_rows(&tab, 80);

    let (row_index, row) = artifact
        .rows
        .iter()
        .enumerate()
        .find(|(_, row)| row.text.contains("the docs"))
        .expect("row with link label");
    assert_eq!(row.links.len(), 1);
    let link = &row.links[0];
    assert_eq!(
        link.target,
        LinkTarget::Url("https://example.com/secret".into())
    );
    assert_eq!(&row.text[link.start..link.end], "the docs");

    let hit = artifact
        .hitboxes
        .iter()
        .find(|hitbox| hitbox.action == HitboxAction::OpenLink(link.target.clone()))
        .expect("open-link hitbox");
    assert_eq!(hit.rect.y as usize, row_index);
    assert_eq!(hit.rect.x as usize, link.start);
    assert_eq!(hit.rect.width as usize, link.end - link.start);

    // Copy text is exactly the visible row: no escapes and no hidden URL
    // metadata beyond whatever the renderer actually shows.
    assert_eq!(artifact.plain_rows()[row_index], row.text);
    assert!(!artifact.plain_rows()[row_index].contains('\u{1b}'));
}

#[test]
fn wrapped_link_rows_keep_ranges_aligned_to_the_right_row() {
    let tab = assistant_tab("prefix words before [docs](https://example.com) after");
    let artifact = build_transcript_rows(&tab, 20);
    let links: Vec<_> = artifact
        .rows
        .iter()
        .flat_map(|row| row.links.iter())
        .collect();
    assert_eq!(links.len(), 1, "a wrapped link should still map: {links:?}");
    let row = artifact
        .rows
        .iter()
        .find(|row| !row.links.is_empty())
        .unwrap();
    assert_eq!(&row.text[links[0].start..links[0].end], "docs");
}

#[test]
fn diff_card_copies_the_original_patch_text() {
    let patch = "--- a/src/main.rs\n+++ b/src/main.rs\n@@ -1 +1 @@\n-old();\n+new();";
    let tab = assistant_tab(&format!("```diff\n{patch}\n```\n"));
    let artifact = build_transcript_rows(&tab, 80);

    let copied = artifact
        .hitboxes
        .iter()
        .find_map(|hitbox| match &hitbox.action {
            HitboxAction::Copy(text) => Some(text.clone()),
            _ => None,
        })
        .expect("diff copy hitbox");
    assert_eq!(copied, patch);
    let visible = artifact.plain_rows().join("\n");
    assert!(visible.contains("+new();"), "{visible}");
    assert!(visible.contains("-old();"), "{visible}");
}

#[test]
fn transcript_hitboxes_map_into_screen_space_and_scroll_out() {
    let mut artifact = TranscriptArtifact::default();
    artifact.hitboxes.push(hit(
        Rect::new(3, 2, 4, 1),
        PRIORITY_TRANSCRIPT,
        0,
        HitboxAction::Copy("x".into()),
    ));
    let area = Rect::new(10, 5, 30, 6);

    let at_top = artifact.screen_hitboxes(area, 0);
    assert_eq!(at_top.len(), 1);
    assert_eq!(at_top[0].rect, Rect::new(13, 7, 4, 1));

    assert!(artifact.screen_hitboxes(area, 3).is_empty());
}

#[test]
fn multi_row_hitboxes_clip_to_the_visible_part_of_a_scrolled_image() {
    let mut artifact = TranscriptArtifact::default();
    artifact.hitboxes.push(hit(
        Rect::new(0, 0, 20, 8),
        PRIORITY_TRANSCRIPT,
        0,
        HitboxAction::ZoomImage { id: "demo".into() },
    ));
    let area = Rect::new(0, 10, 40, 6);

    let visible = artifact.screen_hitboxes(area, 0);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].rect, Rect::new(0, 10, 20, 6));

    // Only the last two rows of the image remain visible at scroll 6.
    let visible = artifact.screen_hitboxes(area, 6);
    assert_eq!(visible.len(), 1);
    assert_eq!(visible[0].rect, Rect::new(0, 10, 20, 2));

    assert!(artifact.screen_hitboxes(area, 8).is_empty());
}

fn outcome_with_lines(lines: &[String], exit_code: i32) -> BashOutcome {
    BashOutcome {
        exit_code: Some(exit_code),
        signal: None,
        output: format!("exit code: {exit_code}\n\n{}\n", lines.join("\n")),
        inline: true,
        path: Some(PathBuf::from("/tmp/session/output/0.log")),
        bytes: lines.join("\n").len() as u64,
        lines: lines.len() as u64,
        truncated: false,
        timed_out: false,
        interrupted: false,
        elapsed: Duration::ZERO,
        git_hook_warning: None,
    }
}

fn image_attachment(id: &str, width: u32, height: u32) -> Attachment {
    Attachment {
        id: id.to_string(),
        mime: "image/png".to_string(),
        bytes: 2048,
        width,
        height,
        path: PathBuf::from(format!("/tmp/attachments/{id}.png")),
        origin: crate::attachment::AttachmentOrigin::Paste,
        animated: false,
        note: None,
    }
}

#[test]
fn user_message_attachment_reserves_an_image_block_after_the_text() {
    let mut tab = AgentTab::new("main", "main");
    tab.session_mut()
        .push_block(BlockKind::User, "what is this?".to_string());
    tab.session_mut()
        .attach_to_block(0, vec![image_attachment("demo", 800, 400)]);

    let artifact = build_transcript_rows(&tab, 80);

    assert_eq!(artifact.images.len(), 1);
    let image = &artifact.images[0];
    assert!(image.top_row > 0, "the image follows the user text");
    assert_eq!(image.attachment.id, "demo");
    assert!(image.display_width <= 56);
    assert!(image.rows >= 1);
    assert!(image.reserved_rows >= image.rows);
    assert!(
        artifact
            .hitboxes
            .iter()
            .any(|hitbox| hitbox.action == HitboxAction::ZoomImage { id: "demo".into() }),
        "the whole placeholder is a zoom target: {:?}",
        artifact.hitboxes
    );
    let open = artifact
        .hitboxes
        .iter()
        .find(|hitbox| matches!(hitbox.action, HitboxAction::OpenLink(LinkTarget::File(_))))
        .expect("open attachment hitbox");
    assert!(
        matches!(&open.action, HitboxAction::OpenLink(LinkTarget::File(path)) if path.ends_with("demo.png")),
        "{:?}",
        open.action
    );
    let copy = artifact
            .hitboxes
            .iter()
            .find(|hitbox| matches!(&hitbox.action, HitboxAction::Copy(text) if text.ends_with("demo.png")))
            .expect("copy attachment hitbox");
    assert!(
        open.z > 1 && copy.z > 1,
        "actions sit above the zoom target"
    );
    let visible = artifact.plain_rows().join("\n");
    assert!(visible.contains("demo.png"), "{visible}");
    assert!(visible.contains("PNG"), "{visible}");
    assert!(visible.contains("800×400"), "{visible}");
    assert!(
        visible.contains("open") && visible.contains("copy"),
        "{visible}"
    );
    assert!(!visible.contains('\u{1b}'), "escape sequence in rows");
}

#[test]
fn animated_attachment_rows_state_motion_is_not_preserved_once() {
    let mut tab = AgentTab::new("main", "main");
    tab.session_mut()
        .push_block(BlockKind::User, "look".to_string());
    let mut attachment = image_attachment("motion", 800, 400);
    attachment.animated = true;
    attachment.note = Some("GIF flattened to first frame; motion is not preserved".to_string());
    tab.session_mut().attach_to_block(0, vec![attachment]);

    let artifact = build_transcript_rows(&tab, 80);
    let visible = artifact.plain_rows().join("\n");

    assert_eq!(
        visible.matches("motion is not preserved").count(),
        1,
        "the note appears once per attachment: {visible}"
    );
}

#[test]
fn inline_image_rows_stay_stable_while_only_text_streams() {
    let mut tab = AgentTab::new("main", "main");
    tab.session_mut()
        .push_block(BlockKind::User, "look".to_string());
    tab.session_mut()
        .attach_to_block(0, vec![image_attachment("stable", 800, 400)]);
    let first = build_transcript_rows(&tab, 80);
    let first_top = first.images[0].top_row;
    let first_rows = first.images[0].reserved_rows;

    tab.session_mut().append_delta("streaming answer text");
    let second = build_transcript_rows(&tab, 80);

    assert_eq!(second.images[0].top_row, first_top);
    assert_eq!(second.images[0].reserved_rows, first_rows);
}

fn tool_tab(card: ToolCard) -> AgentTab {
    let mut tab = AgentTab::new("main", "main");
    tab.session_mut().push_tool_card(card, String::new());
    tab
}

fn numbered_lines(count: usize) -> Vec<String> {
    (0..count).map(|i| format!("line {i}")).collect()
}

#[test]
fn described_call_uses_description_as_its_collapsed_label() {
    let mut card = ToolCard::new("call-described", "git reset --hard origin/main", 120)
        .with_description("Discard all local changes and match remote main")
        .with_fixed_elapsed(Duration::from_millis(300));
    card.finish(outcome_with_lines(&numbered_lines(3), 0));
    let tab = tool_tab(card);

    let rows = build_transcript_rows(&tab, 100).plain_rows();

    assert_eq!(
        rows[0],
        "⌘ Discard all local changes and match remote main · ✓ 0.3s · 3 lines"
    );
    assert!(!rows[0].contains("git reset"), "{rows:#?}");
}

#[test]
fn whitespace_padded_description_is_normalized_and_whitespace_only_falls_back() {
    let mut card = ToolCard::new("call-padded", "rg --files src", 120)
        .with_description("  Discard all local changes and match remote main  ")
        .with_fixed_elapsed(Duration::from_millis(300));
    card.finish(outcome_with_lines(&numbered_lines(3), 0));
    let mut tab = tool_tab(card);
    let rows = build_transcript_rows(&tab, 100).plain_rows();
    assert_eq!(
        rows[0],
        "⌘ Discard all local changes and match remote main · ✓ 0.3s · 3 lines"
    );

    tab.session_mut().expand_call("call-padded".to_string());
    let rows = build_transcript_rows(&tab, 100).plain_rows();
    let header = rows.iter().find(|row| row.contains('╭')).unwrap();
    assert!(
        header.contains("⌘ Discard all local changes and match remote main ·"),
        "{rows:#?}"
    );

    let mut blank = ToolCard::new("call-blank", "rg --files src", 120)
        .with_description(" \n  ")
        .with_fixed_elapsed(Duration::from_millis(300));
    blank.finish(outcome_with_lines(&numbered_lines(3), 0));
    let mut tab = tool_tab(blank);
    let rows = build_transcript_rows(&tab, 100).plain_rows();
    assert_eq!(rows[0], "⌘ rg --files src · ✓ 0.3s · 3 lines");

    tab.session_mut().expand_call("call-blank".to_string());
    let rows = build_transcript_rows(&tab, 100).plain_rows();
    let header = rows.iter().find(|row| row.contains('╭')).unwrap();
    assert!(header.contains("⌘ bash ·"), "{rows:#?}");
}

#[test]
fn described_call_keeps_the_raw_command_as_the_card_body_and_copy_target() {
    let command = "git reset --hard origin/main";
    let mut card = ToolCard::new("call-described", command, 120)
        .with_description("Discard all local changes and match remote main")
        .with_fixed_elapsed(Duration::from_millis(300));
    card.finish(outcome_with_lines(&numbered_lines(3), 0));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-described".to_string());

    let artifact = build_transcript_rows(&tab, 100);
    let rows = artifact.plain_rows();
    let header = rows.iter().find(|row| row.contains('╭')).unwrap();
    assert!(
        header.contains("⌘ Discard all local changes and match remote main"),
        "{rows:#?}"
    );
    assert!(
        rows.iter().any(|row| row.contains(&format!("$ {command}"))),
        "{rows:#?}"
    );
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action == HitboxAction::Copy(command.to_string())
            && rows[hitbox.rect.y as usize].contains(command)
    }));
}

#[test]
fn successful_unexpanded_call_renders_one_quiet_row() {
    let mut card = ToolCard::new("call-quiet", "rg --files src", 120)
        .with_fixed_elapsed(Duration::from_millis(300));
    card.finish(outcome_with_lines(&numbered_lines(3), 0));
    let tab = tool_tab(card);

    let artifact = build_transcript_rows(&tab, 80);
    let rows = artifact.plain_rows();

    assert_eq!(
        rows.len(),
        1,
        "quiet row must not add adjacent rows: {rows:#?}"
    );
    let row = &rows[0];
    assert!(row.contains('⌘'), "{row}");
    assert!(row.contains("rg --files src"), "{row}");
    assert!(row.contains("✓ 0.3s"), "{row}");
    assert!(row.contains("3 lines"), "{row}");
    assert!(!row.contains('╭'), "{row}");
    assert!(!row.contains('╰'), "{row}");
    assert!(!row.contains('│'), "{row}");
    let expand = artifact
        .hitboxes
        .iter()
        .find(|hitbox| {
            hitbox.action
                == HitboxAction::Expand {
                    key: "call-quiet".into(),
                }
        })
        .expect("quiet row expand hitbox");
    assert_eq!(expand.rect.width, 80, "the row hitbox must span the row");
    assert_eq!(expand.priority, PRIORITY_TRANSCRIPT);
}

fn quiet_card(call_id: &str, command: &str, lines: usize, elapsed_ms: u64) -> ToolCard {
    let mut card =
        ToolCard::new(call_id, command, 120).with_fixed_elapsed(Duration::from_millis(elapsed_ms));
    card.finish(outcome_with_lines(&numbered_lines(lines), 0));
    card
}

fn failed_card(call_id: &str, command: &str, exit_code: i32, elapsed_ms: u64) -> ToolCard {
    let mut card =
        ToolCard::new(call_id, command, 120).with_fixed_elapsed(Duration::from_millis(elapsed_ms));
    card.finish(outcome_with_lines(&numbered_lines(2), exit_code));
    card
}

fn run_tab(cards: Vec<ToolCard>) -> AgentTab {
    let mut tab = AgentTab::new("main", "main");
    for card in cards {
        tab.session_mut().push_tool_card(card, String::new());
    }
    tab
}

#[test]
fn adjacent_tool_calls_render_one_row_each_without_a_group_header() {
    let mut tab = run_tab(vec![
        quiet_card("call-a", "cargo test", 2, 300),
        quiet_card("call-b", "rg --files", 24, 400),
    ]);
    tab.session_mut()
        .push_block(BlockKind::Assistant, "between them".to_string());
    tab.session_mut()
        .push_tool_card(quiet_card("call-c", "git status", 2, 500), String::new());

    let artifact = build_transcript_rows(&tab, 80);
    let rows = artifact.plain_rows();
    let joined = rows.join("\n");

    let tool_rows: Vec<&String> = rows.iter().filter(|row| row.contains('⌘')).collect();
    assert_eq!(
        tool_rows.len(),
        3,
        "each call is exactly one row, with no group header: {rows:#?}"
    );
    assert!(!joined.contains("calls"), "{joined}");
    assert!(joined.contains("between them"), "{joined}");
    for command in ["cargo test", "rg --files", "git status"] {
        assert_eq!(
            rows.iter().filter(|row| row.contains(command)).count(),
            1,
            "each call renders once: {rows:#?}"
        );
        assert!(
            rows.iter()
                .any(|row| row.contains(command) && row.contains('✓')),
            "{rows:#?}"
        );
    }
}

#[test]
fn tool_rows_show_failures_inline_without_a_run_summary() {
    let tab = run_tab(vec![
        quiet_card("call-a", "cargo test", 2, 300),
        failed_card("call-b", "rg --files", 101, 2100),
        quiet_card("call-c", "git status", 2, 500),
    ]);

    let rows = build_transcript_rows(&tab, 100).plain_rows();
    let joined = rows.join("\n");

    assert!(
        joined.contains("⌘ rg --files · ✖ exit 101 · 2.1s"),
        "{joined}"
    );
    assert!(!joined.contains("failed"), "{joined}");
    assert!(!joined.contains("calls"), "{joined}");
    assert_eq!(rows.len(), 3, "{rows:#?}");
}

#[test]
fn running_calls_stay_collapsed_until_expanded() {
    let running = |call_id: &str, command: &str| {
        ToolCard::new(call_id, command, 120).with_fixed_elapsed(Duration::from_millis(300))
    };
    let mut tab = run_tab(vec![
        running("call-a", "cargo test"),
        running("call-b", "rg --files"),
    ]);
    tab.session_mut()
        .set_cancel_for_test(Some(tokio_util::sync::CancellationToken::new()));

    let busy = build_transcript_rows(&tab, 100);
    let busy_rows = busy.plain_rows();
    assert_eq!(busy_rows.len(), 2, "{busy_rows:#?}");
    assert!(
        busy_rows
            .iter()
            .all(|row| row.contains('⌘') && !row.contains('$')),
        "running calls stay collapsed: {busy_rows:#?}"
    );
    assert!(
        busy_rows.join("\n").contains("● running 0.3s"),
        "{busy_rows:#?}"
    );

    tab.session_mut().expand_call("call-a".to_string());
    let expanded = build_transcript_rows(&tab, 100).plain_rows();
    assert!(
        expanded.iter().any(|row| row.contains("$ cargo test")),
        "the clicked call expands while running: {expanded:#?}"
    );
    assert!(
        !expanded.iter().any(|row| row.contains("$ rg --files")),
        "the other call stays collapsed: {expanded:#?}"
    );
}

#[test]
fn failed_call_collapses_and_expands_on_demand() {
    let mut tab = run_tab(vec![
        quiet_card("call-a", "cargo test", 2, 300),
        failed_card("call-b", "rg --files", 101, 2100),
    ]);

    let artifact = build_transcript_rows(&tab, 100);
    let rows = artifact.plain_rows();
    assert!(
        !rows.iter().any(|row| row.contains("$ rg --files")),
        "a failing call is collapsed by default: {rows:#?}"
    );
    let expand = artifact
        .hitboxes
        .iter()
        .find(|hitbox| {
            matches!(
                &hitbox.action,
                HitboxAction::Expand { key } if key == "call-b"
            )
        })
        .expect("failed row stays expandable");
    assert_eq!(expand.rect.height, 1);

    tab.session_mut().expand_call("call-b".to_string());
    let reopened = build_transcript_rows(&tab, 100);
    assert!(
        reopened
            .plain_rows()
            .iter()
            .any(|row| row.contains("$ rg --files")),
        "clicking the failed row opens its card"
    );
    assert!(reopened.hitboxes.iter().any(|hitbox| matches!(
        &hitbox.action,
        HitboxAction::Collapse { key } if key == "call-b"
    )));
}

#[test]
fn expanded_calls_render_cards_in_order_while_neighbours_stay_rows() {
    let mut tab = run_tab(vec![
        quiet_card("call-a", "first command", 2, 300),
        quiet_card("call-b", "second command", 2, 400),
    ]);
    tab.session_mut().expand_call("call-a".to_string());
    tab.session_mut().expand_call("call-b".to_string());

    let artifact = build_transcript_rows(&tab, 100);
    let rows = artifact.plain_rows();
    let first = rows.iter().position(|row| row.contains("$ first command"));
    let second = rows.iter().position(|row| row.contains("$ second command"));
    assert!(first.is_some() && second.is_some(), "{rows:#?}");
    assert!(first < second, "cards keep their original order: {rows:#?}");
    assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
        &hitbox.action,
        HitboxAction::Collapse { key } if key == "call-a"
    )));
    assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
        &hitbox.action,
        HitboxAction::Collapse { key } if key == "call-b"
    )));
}

#[test]
fn replayed_tool_blocks_render_collapsed_rows_and_expand_on_demand() {
    let mut tab = AgentTab::new("main", "main");
    for body in [
        "$ cargo test\n  ✓ exit 0 · 120 bytes · 2 lines",
        "$ rg --files\n  ✖ exit 1 · 40 bytes · 0 lines",
    ] {
        tab.session_mut()
            .push_block(BlockKind::Tool, body.to_string());
    }

    let artifact = build_transcript_rows(&tab, 100);
    let rows = artifact.plain_rows();
    let joined = rows.join("\n");
    assert_eq!(rows.len(), 2, "{rows:#?}");
    assert!(!joined.contains("calls"), "{rows:#?}");
    assert!(
        !joined.contains('$'),
        "replayed calls start collapsed: {rows:#?}"
    );
    assert!(joined.contains("⌘ cargo test · ✓ exit 0"), "{rows:#?}");
    assert!(joined.contains("⌘ rg --files · ✖ exit 1"), "{rows:#?}");
    assert!(
        artifact.hitboxes.iter().any(|hitbox| matches!(
            &hitbox.action,
            HitboxAction::Expand { key } if key == "block:0"
        )),
        "a replayed row can reveal its persisted body"
    );

    tab.session_mut().expand_call("block:0".to_string());
    let expanded = build_transcript_rows(&tab, 100);
    assert!(
        expanded
            .plain_rows()
            .iter()
            .any(|row| row.contains("$ cargo test")),
        "{:#?}",
        expanded.plain_rows()
    );
    assert!(expanded.hitboxes.iter().any(|hitbox| matches!(
        &hitbox.action,
        HitboxAction::Collapse { key } if key == "block:0"
    )));
}

#[test]
fn collapsed_rows_are_much_shorter_than_expanded_cards() {
    let cards = (0..5)
        .map(|index| {
            quiet_card(
                &format!("call-{index}"),
                &format!("command {index}"),
                2,
                300,
            )
        })
        .collect();
    let mut tab = run_tab(cards);

    let folded = build_transcript_rows(&tab, 100);
    assert_eq!(
        folded.rows.len(),
        5,
        "five collapsed calls are exactly five rows: {:#?}",
        folded.plain_rows()
    );

    for index in 0..5 {
        tab.session_mut().expand_call(format!("call-{index}"));
    }
    let expanded = build_transcript_rows(&tab, 100);
    assert!(
        expanded.rows.len() > folded.rows.len() * 2,
        "expanded full cards must be materially taller: folded={} expanded={}",
        folded.rows.len(),
        expanded.rows.len()
    );
}

#[test]
fn per_call_expansion_opens_one_card_while_neighbours_stay_rows() {
    let mut tab = run_tab(vec![
        quiet_card("call-a", "first command", 2, 300),
        quiet_card("call-b", "second command", 2, 400),
    ]);
    tab.session_mut().expand_call("call-a".to_string());

    let artifact = build_transcript_rows(&tab, 100);
    let rows = artifact.plain_rows();
    assert!(!rows.join("\n").contains("calls"));
    assert!(
        rows.iter().any(|row| row.contains("$ first command")),
        "{rows:#?}"
    );
    assert!(
        !rows.iter().any(|row| row.contains("$ second command")),
        "only the clicked call opens; the other stays a row: {rows:#?}"
    );
    assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
        &hitbox.action,
        HitboxAction::Collapse { key } if key == "call-a"
    )));
    assert!(artifact.hitboxes.iter().any(|hitbox| matches!(
        &hitbox.action,
        HitboxAction::Expand { key } if key == "call-b"
    )));
}

#[test]
fn narrow_rows_clip_to_the_width_without_losing_the_badge() {
    let cards = (0..3)
        .map(|index| {
            quiet_card(
                &format!("call-{index}"),
                "a very long command line that must be clipped",
                24,
                300,
            )
        })
        .collect();
    let mut tab = run_tab(cards);
    let width = 20;

    let folded = build_transcript_rows(&tab, width);
    assert!(
        folded.rows.iter().all(|row| row.text.width() <= width),
        "{:#?}",
        folded.plain_rows()
    );
    assert!(
        folded.plain_rows()[0].contains('✓'),
        "the status badge survives narrow widths: {:#?}",
        folded.plain_rows()
    );

    tab.session_mut().expand_call("call-0".to_string());
    let expanded = build_transcript_rows(&tab, width);
    assert!(
        expanded.rows.iter().all(|row| row.text.width() <= width),
        "{:#?}",
        expanded.plain_rows()
    );
}

#[test]
fn presentation_collapses_every_unexpanded_call_regardless_of_outcome() {
    let running = ToolCard::new("running", "sleep 2", 30);
    assert_eq!(
        running.presentation(false),
        ToolCallPresentation::CompactRow
    );
    assert_eq!(running.presentation(true), ToolCallPresentation::Card);

    let mut success = ToolCard::new("success", "true", 30);
    success.finish(outcome_with_lines(&[], 0));
    assert_eq!(
        success.presentation(false),
        ToolCallPresentation::CompactRow
    );
    assert_eq!(success.presentation(true), ToolCallPresentation::Card);

    let mut failed = ToolCard::new("failed", "false", 30);
    failed.finish(outcome_with_lines(&[], 1));
    assert_eq!(failed.presentation(false), ToolCallPresentation::CompactRow);
    assert_eq!(failed.presentation(true), ToolCallPresentation::Card);

    let mut timed_out = ToolCard::new("timeout", "sleep 2", 30);
    let mut outcome = outcome_with_lines(&[], 124);
    outcome.timed_out = true;
    timed_out.finish(outcome);
    assert_eq!(
        timed_out.presentation(false),
        ToolCallPresentation::CompactRow
    );

    let mut interrupted = ToolCard::new("interrupt", "sleep 2", 30);
    let mut outcome = outcome_with_lines(&[], 124);
    outcome.interrupted = true;
    interrupted.finish(outcome);
    assert_eq!(
        interrupted.presentation(false),
        ToolCallPresentation::CompactRow
    );
}

#[test]
fn interrupted_call_collapses_to_a_muted_row() {
    let mut interrupted = quiet_card("call-a", "sleep 30", 0, 700);
    let mut outcome = outcome_with_lines(&numbered_lines(2), 124);
    outcome.interrupted = true;
    interrupted.finish(outcome);
    let tab = run_tab(vec![interrupted]);

    let artifact = build_transcript_rows(&tab, 100);
    let rows = artifact.plain_rows();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert!(rows[0].contains("✖ interrupted · 0.7s"), "{rows:#?}");
    assert!(!rows[0].contains('$'), "{rows:#?}");
}

#[test]
fn tool_output_preview_points_at_non_inline_output_and_hides_empty_output() {
    let mut pointer = outcome_with_lines(&numbered_lines(2), 0);
    pointer.inline = false;
    pointer.path = Some(PathBuf::from("/tmp/session/output/42.log"));
    assert_eq!(
        tool_output_preview(&pointer),
        ToolOutputPreview::Pointer(PathBuf::from("/tmp/session/output/42.log"))
    );

    let empty = outcome_with_lines(&[], 0);
    assert_eq!(tool_output_preview(&empty), ToolOutputPreview::None);
}

#[test]
fn tool_output_preview_shows_all_inline_lines_for_every_outcome() {
    let success = outcome_with_lines(&numbered_lines(8), 0);
    assert_eq!(
        tool_output_preview(&success),
        ToolOutputPreview::All(numbered_lines(8))
    );

    let failure = outcome_with_lines(&numbered_lines(30), 101);
    assert_eq!(
        tool_output_preview(&failure),
        ToolOutputPreview::All(numbered_lines(30))
    );

    let mut timed_out = outcome_with_lines(&numbered_lines(20), 124);
    timed_out.timed_out = true;
    assert_eq!(
        tool_output_preview(&timed_out),
        ToolOutputPreview::All(numbered_lines(20))
    );

    let mut interrupted = outcome_with_lines(&numbered_lines(20), 124);
    interrupted.interrupted = true;
    assert_eq!(
        tool_output_preview(&interrupted),
        ToolOutputPreview::All(numbered_lines(20))
    );
}

#[test]
fn quiet_row_clips_command_without_losing_the_status_or_overflowing() {
    let mut card = ToolCard::new(
        "call-narrow-row",
        "rg --files --hidden --glob '!target' --glob '!node_modules' src tests",
        120,
    )
    .with_fixed_elapsed(Duration::from_millis(1200));
    card.finish(outcome_with_lines(&numbered_lines(3), 0));
    let tab = tool_tab(card);

    for width in [60, 40, 24] {
        let artifact = build_transcript_rows(&tab, width);
        let rows = artifact.plain_rows();
        assert_eq!(rows.len(), 1, "{width}: {rows:#?}");
        assert!(rows[0].width() <= width, "{width}: {:?}", rows[0]);
        assert!(rows[0].contains("✓ 1.2s"), "{width}: {:?}", rows[0]);
        assert!(rows[0].contains("3 lines"), "{width}: {:?}", rows[0]);
        assert!(rows[0].contains('…'), "{width}: {:?}", rows[0]);
    }

    // When even the hint cannot fit, the status still survives and the
    // command takes the remaining columns.
    let artifact = build_transcript_rows(&tab, 16);
    let rows = artifact.plain_rows();
    assert_eq!(rows.len(), 1, "{rows:#?}");
    assert!(rows[0].width() <= 16, "{rows:?}");
    assert!(rows[0].contains("✓ 1.2s"), "{rows:?}");
    assert!(!rows[0].contains("3 lines"), "{rows:?}");
}

#[test]
fn quiet_row_shows_the_non_inline_output_pointer() {
    let mut card = ToolCard::new("call-path", "cargo test", 120)
        .with_fixed_elapsed(Duration::from_millis(300));
    let mut outcome = outcome_with_lines(&[], 0);
    outcome.inline = false;
    outcome.path = Some(PathBuf::from("/tmp/session/output/42.log"));
    card.finish(outcome);
    let tab = tool_tab(card);

    let row = build_transcript_rows(&tab, 100).plain_rows().join("\n");
    assert!(row.contains("→ /tmp/session/output/42.log"), "{row}");
    assert!(!row.contains("0 lines"), "{row}");
}

#[test]
fn quiet_row_omits_the_hint_when_there_is_no_output() {
    let mut card =
        ToolCard::new("call-empty", "true", 120).with_fixed_elapsed(Duration::from_millis(300));
    card.finish(outcome_with_lines(&[], 0));
    let tab = tool_tab(card);

    let row = build_transcript_rows(&tab, 80).plain_rows().join("\n");
    assert!(row.contains("✓ 0.3s"), "{row}");
    assert!(!row.contains("lines"), "{row}");
    assert!(!row.contains('→'), "{row}");
}

#[test]
fn quiet_row_falls_back_to_bytes_for_unterminated_output() {
    let mut card = ToolCard::new("call-bytes", "printf hi", 120)
        .with_fixed_elapsed(Duration::from_millis(300));
    let mut outcome = outcome_with_lines(&[], 0);
    outcome.output = "exit code: 0\n\nhi".to_string();
    outcome.lines = 0;
    outcome.bytes = 2;
    card.finish(outcome);
    let tab = tool_tab(card);

    let row = build_transcript_rows(&tab, 80).plain_rows().join("\n");
    assert!(row.contains("2 bytes"), "{row}");
}

#[test]
fn finished_call_freezes_its_elapsed_time() {
    let mut card = ToolCard::new("call-frozen", "true", 120);
    card.started -= Duration::from_secs(5);
    card.finish(outcome_with_lines(&[], 0));
    let frozen = card.elapsed(Instant::now());
    assert!(frozen >= Duration::from_secs(5), "{frozen:?}");
    assert_eq!(
        card.elapsed(Instant::now() + Duration::from_secs(10)),
        frozen,
        "a finished call's duration must not keep growing"
    );
}

#[test]
fn running_and_failed_calls_keep_compact_rows_until_expanded() {
    let running =
        ToolCard::new("call-running", "sleep 2", 30).with_fixed_elapsed(Duration::from_secs(1));
    let collapsed = build_transcript_rows(&tool_tab(running.clone()), 80)
        .plain_rows()
        .join("\n");
    assert!(collapsed.contains("● running 1.0s"), "{collapsed}");
    assert!(!collapsed.contains('╭'), "{collapsed}");

    let mut expanded = tool_tab(running);
    expanded
        .session_mut()
        .expand_call("call-running".to_string());
    let running_rows = build_transcript_rows(&expanded, 80).plain_rows().join("\n");
    assert!(running_rows.contains('╭'), "{running_rows}");
    assert!(running_rows.contains("● running 1.0s"), "{running_rows}");
    assert!(running_rows.contains("timeout 30s"), "{running_rows}");

    let mut failed =
        ToolCard::new("call-failed", "false", 30).with_fixed_elapsed(Duration::from_secs(1));
    failed.finish(outcome_with_lines(&["boom".to_string()], 101));
    let collapsed = build_transcript_rows(&tool_tab(failed.clone()), 80)
        .plain_rows()
        .join("\n");
    assert!(collapsed.contains("✖ exit 101 · 1.0s"), "{collapsed}");
    assert!(!collapsed.contains('╭'), "{collapsed}");

    let mut expanded = tool_tab(failed);
    expanded
        .session_mut()
        .expand_call("call-failed".to_string());
    let failed_rows = build_transcript_rows(&expanded, 80).plain_rows().join("\n");
    assert!(failed_rows.contains('╭'), "{failed_rows}");
    assert!(failed_rows.contains("✖ exit 101 · 1.0s"), "{failed_rows}");
    assert!(failed_rows.contains("boom"), "{failed_rows}");
}

#[test]
fn expanded_quiet_success_card_still_offers_collapse() {
    let mut card = ToolCard::new("call-expanded-quiet", "rg --files src", 120)
        .with_fixed_elapsed(Duration::from_millis(300));
    card.finish(outcome_with_lines(&numbered_lines(3), 0));
    let mut tab = tool_tab(card);
    tab.session_mut()
        .expand_call("call-expanded-quiet".to_string());

    let artifact = build_transcript_rows(&tab, 80);
    let visible = artifact.plain_rows().join("\n");
    assert!(visible.contains('╭'), "{visible}");
    assert!(visible.contains("$ rg --files src"), "{visible}");
    assert!(visible.contains("collapse"), "{visible}");
    assert!(!visible.contains("lines hidden"), "{visible}");
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action
            == HitboxAction::Collapse {
                key: "call-expanded-quiet".into(),
            }
    }));
}

#[test]
fn expanded_empty_success_card_still_offers_collapse() {
    let mut card = ToolCard::new("call-empty-expanded", "true", 120)
        .with_fixed_elapsed(Duration::from_millis(300));
    card.finish(outcome_with_lines(&[], 0));
    let mut tab = tool_tab(card);
    tab.session_mut()
        .expand_call("call-empty-expanded".to_string());

    let artifact = build_transcript_rows(&tab, 80);
    assert!(artifact.plain_rows().join("\n").contains("collapse"));
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action
            == HitboxAction::Collapse {
                key: "call-empty-expanded".into(),
            }
    }));
}

#[test]
fn quiet_success_row_does_not_show_preview_until_expanded() {
    let lines = numbered_lines(30);
    let mut card =
        ToolCard::new("call-1", "seq 30", 120).with_fixed_elapsed(Duration::from_millis(1200));
    card.finish(outcome_with_lines(&lines, 0));
    let mut tab = tool_tab(card);

    let artifact = build_transcript_rows(&tab, 80);
    let visible = artifact.plain_rows().join("\n");
    assert_eq!(artifact.rows.len(), 1, "{visible}");
    assert!(visible.contains("30 lines"), "{visible}");
    assert!(!visible.contains("line 0"), "{visible}");
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action
            == HitboxAction::Expand {
                key: "call-1".into(),
            }
    }));

    tab.session_mut().expand_call("call-1".to_string());
    let expanded = build_transcript_rows(&tab, 80).plain_rows().join("\n");
    assert!(expanded.contains("line 0"), "{expanded}");
    assert!(expanded.contains("line 29"), "{expanded}");
    assert!(expanded.contains("30 lines · collapse"), "{expanded}");
}

#[test]
fn expanded_tool_card_shows_every_output_line_and_a_collapse_control() {
    let lines = numbered_lines(30);
    let mut card =
        ToolCard::new("call-1", "seq 30", 120).with_fixed_elapsed(Duration::from_millis(1200));
    card.finish(outcome_with_lines(&lines, 0));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-1".to_string());

    let artifact = build_transcript_rows(&tab, 80);
    let visible = artifact.plain_rows().join("\n");

    assert!(visible.contains("line 15"), "{visible}");
    assert!(!visible.contains("lines hidden"), "{visible}");
    assert!(visible.contains("30 lines · collapse"), "{visible}");
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action
            == HitboxAction::Collapse {
                key: "call-1".into(),
            }
    }));
}

#[test]
fn tool_card_copies_the_command_exactly_without_prompt_or_chrome() {
    let command = "cargo test -- --nocapture";
    let card = ToolCard::new("call-9", command, 120).with_fixed_elapsed(Duration::from_millis(500));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-9".to_string());

    let artifact = build_transcript_rows(&tab, 80);
    let copied = artifact
        .hitboxes
        .iter()
        .find_map(|hitbox| match &hitbox.action {
            HitboxAction::Copy(text) => Some(text.clone()),
            _ => None,
        })
        .expect("command copy hitbox");
    assert_eq!(copied, command);
    assert!(!copied.contains("$ "));
    let visible = artifact.plain_rows().join("\n");
    assert!(visible.contains("$ cargo test"), "{visible}");
    assert!(!visible.contains('\u{1b}'), "escape sequence in rows");
}

#[test]
fn running_tool_card_shows_live_elapsed_indicator_and_timeout() {
    let card =
        ToolCard::new("call-2", "sleep 2", 30).with_fixed_elapsed(Duration::from_millis(1200));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-2".to_string());

    let visible = build_transcript_rows(&tab, 80).plain_rows().join("\n");
    assert!(
        visible.contains("● running 1.2s · timeout 30s"),
        "{visible}"
    );
}

#[test]
fn failed_tool_card_uses_error_badge_and_exit_code() {
    let mut card =
        ToolCard::new("call-3", "false", 30).with_fixed_elapsed(Duration::from_millis(2500));
    card.finish(outcome_with_lines(&["boom".to_string()], 101));
    let collapsed = build_transcript_rows(&tool_tab(card.clone()), 80)
        .plain_rows()
        .join("\n");
    assert!(collapsed.contains("✖ exit 101 · 2.5s"), "{collapsed}");
    assert!(!collapsed.contains("boom"), "{collapsed}");

    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-3".to_string());
    let visible = build_transcript_rows(&tab, 80).plain_rows().join("\n");
    assert!(visible.contains("✖ exit 101 · 2.5s"), "{visible}");
    assert!(visible.contains("boom"), "{visible}");
}

#[test]
fn expanded_huge_failure_shows_every_output_line_without_elision() {
    let mut card =
        ToolCard::new("call-huge", "seq 30", 120).with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(&numbered_lines(30), 101));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-huge".to_string());

    let artifact = build_transcript_rows(&tab, 120);
    let visible = artifact.plain_rows().join("\n");
    assert!(!visible.contains("elided"), "{visible}");
    assert!(!visible.contains("lines hidden"), "{visible}");
    assert!(visible.contains("line 0"), "{visible}");
    assert!(visible.contains("line 29"), "{visible}");
    assert!(visible.contains("30 lines · collapse"), "{visible}");
}

#[test]
fn expanded_failure_tail_shows_every_line() {
    let mut card =
        ToolCard::new("call-tail", "seq 10", 120).with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(&numbered_lines(10), 101));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-tail".to_string());

    let artifact = build_transcript_rows(&tab, 120);
    let visible = artifact.plain_rows().join("\n");
    assert!(!visible.contains("lines hidden"), "{visible}");
    for line in 0..10 {
        assert!(visible.contains(&format!("line {line}")), "{visible}");
    }
}

#[test]
fn moderate_failure_tail_keeps_an_expand_control_to_show_everything() {
    let mut card =
        ToolCard::new("call-tail-toggle", "seq 10", 120).with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(&numbered_lines(10), 101));
    let mut tab = tool_tab(card);

    let artifact = build_transcript_rows(&tab, 120);
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action
            == HitboxAction::Expand {
                key: "call-tail-toggle".into(),
            }
    }));

    tab.session_mut()
        .expand_call("call-tail-toggle".to_string());
    let artifact = build_transcript_rows(&tab, 120);
    let visible = artifact.plain_rows().join("\n");
    assert!(visible.contains("line 0"), "{visible}");
    assert!(visible.contains("line 9"), "{visible}");
    assert!(!visible.contains("lines hidden"), "{visible}");
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action
            == HitboxAction::Collapse {
                key: "call-tail-toggle".into(),
            }
    }));
}

#[test]
fn non_inline_failed_card_shows_only_the_pointer() {
    let mut card =
        ToolCard::new("call-pointer", "cargo test", 120).with_fixed_elapsed(Duration::from_secs(1));
    let mut outcome = outcome_with_lines(&numbered_lines(20), 101);
    outcome.inline = false;
    outcome.path = Some(PathBuf::from("/tmp/session/output/42.log"));
    card.finish(outcome);
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-pointer".to_string());

    let visible = build_transcript_rows(&tab, 120).plain_rows().join("\n");
    assert!(
        visible.contains("→ /tmp/session/output/42.log"),
        "{visible}"
    );
    assert!(!visible.contains("line 0"), "{visible}");
    assert!(!visible.contains("line 19"), "{visible}");
    assert!(!visible.contains("elided"), "{visible}");
    assert!(!visible.contains("hidden"), "{visible}");
}

#[test]
fn empty_failure_card_renders_no_blank_preview_row() {
    let mut card = ToolCard::new("call-empty-failure", "false", 120)
        .with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(&[], 101));
    let mut tab = tool_tab(card);
    tab.session_mut()
        .expand_call("call-empty-failure".to_string());

    let artifact = build_transcript_rows(&tab, 120);
    let rows = artifact.plain_rows();
    assert_eq!(
        rows.len(),
        4,
        "header, command, bottom border, trailing blank only: {rows:#?}"
    );
    assert!(rows[0].contains('╭'), "{rows:#?}");
    assert!(rows[1].contains("$ false"), "{rows:#?}");
    assert!(rows[2].contains('╰'), "{rows:#?}");
}

#[test]
fn wrapped_failure_tail_rows_stay_inside_the_card() {
    let long = "q".repeat(200);
    let mut card = ToolCard::new("call-long-tail", "cat long.txt", 120)
        .with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(std::slice::from_ref(&long), 101));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-long-tail".to_string());

    let width = 60;
    let artifact = build_transcript_rows(&tab, width);
    let rows = artifact.plain_rows();
    assert!(rows.iter().all(|row| row.width() <= width), "{rows:#?}");
    let q_rows: Vec<&String> = rows.iter().filter(|row| row.contains('q')).collect();
    assert!(q_rows.len() > 1, "the tail did not wrap: {rows:#?}");
    for row in q_rows {
        assert!(
            row.trim_end().ends_with('│'),
            "wrapped row lost its right border: {row:?}"
        );
    }
}

#[test]
fn tool_card_header_is_one_framed_row_with_status_and_no_floating_status_line() {
    let card =
        ToolCard::new("call-4", "sleep 2", 30).with_fixed_elapsed(Duration::from_millis(1200));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-4".to_string());

    let rows = build_transcript_rows(&tab, 80).plain_rows();
    let headers: Vec<&String> = rows.iter().filter(|row| row.contains("⌘ bash")).collect();
    assert_eq!(headers.len(), 1, "expected one header row: {rows:#?}");
    assert!(headers[0].starts_with("  ╭─ "), "{:?}", headers[0]);
    assert!(headers[0].contains("● running 1.2s"), "{:?}", headers[0]);
    assert!(headers[0].trim_end().ends_with('╮'), "{:?}", headers[0]);
    assert!(!rows.iter().any(|row| row.trim_start().starts_with("● ")));
}

#[test]
fn long_tool_output_wraps_inside_the_card_without_breaking_the_right_border() {
    let long = "q".repeat(200);
    let mut card =
        ToolCard::new("call-long", "cat long.txt", 30).with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(std::slice::from_ref(&long), 0));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-long".to_string());

    let width = 60;
    let rows = build_transcript_rows(&tab, width).plain_rows();

    assert!(
        rows.iter().all(|row| row.width() <= width),
        "a row overflowed the pane: {:?}",
        rows.iter()
            .map(|row| (row.width(), row.as_str()))
            .collect::<Vec<_>>()
    );
    let output_rows: Vec<&String> = rows.iter().filter(|row| row.contains('q')).collect();
    assert!(output_rows.len() > 1, "long output did not wrap: {rows:#?}");
    for row in &output_rows {
        assert!(
            row.trim_end().ends_with('│'),
            "wrapped row lost its right border: {row:?}"
        );
    }
    let q_count: usize = output_rows.iter().map(|row| row.matches('q').count()).sum();
    assert_eq!(q_count, long.len());
}

#[test]
fn narrow_tool_card_header_drops_actions_before_the_status() {
    let card =
        ToolCard::new("call-narrow", "cargo test", 30).with_fixed_elapsed(Duration::from_secs(1));
    let tab = tool_tab(card);

    let visible = build_transcript_rows(&tab, 40).plain_rows().join("\n");
    assert!(visible.contains("● running 1.0s"), "{visible}");
    assert!(!visible.contains("copy cmd"), "{visible}");

    // Even at a very narrow width the identity prefix yields before the
    // badge, so the status survives.
    let visible = build_transcript_rows(&tab, 24).plain_rows().join("\n");
    assert!(visible.contains("● running 1.0s"), "{visible}");
    assert!(!visible.contains("⌘ bash"), "{visible}");
}

#[test]
fn narrow_failed_tool_card_keeps_retry_after_copy_is_dropped() {
    let mut card = ToolCard::new("call-retry-narrow", "cargo test", 120)
        .with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(&["boom".to_string()], 101));
    let mut tab = tool_tab(card.clone());
    tab.session_mut().record_retry(retry_from(&card));
    tab.session_mut()
        .expand_call("call-retry-narrow".to_string());

    let visible = build_transcript_rows(&tab, 50).plain_rows().join("\n");
    assert!(visible.contains("↻ retry"), "{visible}");
    assert!(!visible.contains("copy cmd"), "{visible}");
    assert!(visible.contains("✖ exit 101 · 1.0s"), "{visible}");
}

fn retry_from(card: &ToolCard) -> RetryCall {
    RetryCall::new(
        card.call_id.clone(),
        card.command.clone(),
        card.outcome.clone().expect("completed card"),
    )
}

#[test]
fn retry_affordance_is_offered_only_for_a_recorded_failed_call() {
    let mut failed =
        ToolCard::new("call-1", "cargo test", 30).with_fixed_elapsed(Duration::from_secs(1));
    failed.finish(outcome_with_lines(&["boom".to_string()], 101));
    let mut tab = tool_tab(failed.clone());

    let artifact = build_transcript_rows(&tab, 80);
    assert!(artifact
        .hitboxes
        .iter()
        .all(|hitbox| !matches!(hitbox.action, HitboxAction::Retry { .. })));
    assert!(!artifact.plain_rows().join("\n").contains("retry"));

    tab.session_mut().record_retry(retry_from(&failed));
    tab.session_mut().expand_call("call-1".to_string());
    let artifact = build_transcript_rows(&tab, 80);
    assert!(artifact.plain_rows().join("\n").contains("↻ retry"));
    assert!(artifact.hitboxes.iter().any(|hitbox| {
        hitbox.action
            == HitboxAction::Retry {
                call_id: "call-1".into(),
            }
    }));
}

#[test]
fn retry_affordance_is_hidden_while_the_tab_is_busy() {
    let mut failed =
        ToolCard::new("call-1", "cargo test", 30).with_fixed_elapsed(Duration::from_secs(1));
    failed.finish(outcome_with_lines(&["boom".to_string()], 101));
    let mut tab = tool_tab(failed.clone());
    tab.session_mut().record_retry(retry_from(&failed));
    tab.session_mut()
        .set_cancel_for_test(Some(tokio_util::sync::CancellationToken::new()));
    tab.session_mut().expand_call("call-1".to_string());

    let artifact = build_transcript_rows(&tab, 80);
    assert!(artifact
        .hitboxes
        .iter()
        .all(|hitbox| !matches!(hitbox.action, HitboxAction::Retry { .. })));
}

#[test]
fn retry_prompt_carries_the_command_and_compact_failure_summary() {
    let outcome = outcome_with_lines(
        &[
            "error: expected `;`".to_string(),
            "error: aborting due to previous error".to_string(),
            "third line".to_string(),
            "fourth line".to_string(),
        ],
        101,
    );
    let retry = RetryCall::new("call-1", "cargo check", outcome);
    let prompt = retry.prompt();

    assert!(prompt.contains("Command:\ncargo check"), "{prompt}");
    assert!(prompt.contains("Failure: exit 101"), "{prompt}");
    assert!(prompt.contains("error: expected `;`"), "{prompt}");
    assert!(prompt.contains("third line"), "{prompt}");
    assert!(!prompt.contains("fourth line"), "{prompt}");
}

#[test]
fn selection_highlight_never_splits_combining_marks_or_zwj_emoji() {
    let family = "👨‍👩‍👧‍👦";
    let row = plain_row(format!("a{family}b"), theme::text());
    let selection = Selection {
        anchor: Some(crate::tui::selection::Position::new(0, 1)),
        head: Some(crate::tui::selection::Position::new(0, 3)),
        dragging: false,
    };
    let line = styled_transcript_row_with_hover(&row, 0, &selection, None, false);
    let selected: Vec<&str> = line
        .spans
        .iter()
        .filter(|span| span.style == theme::selection(false))
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(selected, vec![family]);

    let row = plain_row("ae\u{301}b", theme::text());
    let selection = Selection {
        anchor: Some(crate::tui::selection::Position::new(0, 1)),
        head: Some(crate::tui::selection::Position::new(0, 2)),
        dragging: false,
    };
    let line = styled_transcript_row_with_hover(&row, 0, &selection, None, false);
    let selected: Vec<&str> = line
        .spans
        .iter()
        .filter(|span| span.style == theme::selection(false))
        .map(|span| span.content.as_ref())
        .collect();
    assert_eq!(selected, vec!["e\u{301}"]);
}

#[test]
fn failure_summary_covers_signal_timeout_and_interrupt() {
    let mut outcome = outcome_with_lines(&[], 1);
    outcome.exit_code = None;
    outcome.signal = Some(9);
    assert_eq!(RetryCall::new("c", "x", outcome).summary(), "signal 9");

    let mut outcome = outcome_with_lines(&[], 124);
    outcome.timed_out = true;
    assert_eq!(
        RetryCall::new("c", "x", outcome).summary(),
        "timed out (exit 124)"
    );

    let mut outcome = outcome_with_lines(&[], 124);
    outcome.interrupted = true;
    assert_eq!(RetryCall::new("c", "x", outcome).summary(), "interrupted");
}

#[test]
fn wrap_text_with_joins_reports_space_and_mid_word_splits() {
    assert_eq!(
        wrap_text_with_joins("hello world", 7),
        vec![
            ("hello".to_string(), WrapJoin::Hard),
            ("world".to_string(), WrapJoin::Space),
        ]
    );
    assert_eq!(
        wrap_text_with_joins("abcdef", 3),
        vec![
            ("abc".to_string(), WrapJoin::Hard),
            ("def".to_string(), WrapJoin::None),
        ]
    );
    assert_eq!(
        wrap_text_with_joins("ab abcdef", 4),
        vec![
            ("ab".to_string(), WrapJoin::Hard),
            ("abcd".to_string(), WrapJoin::Space),
            ("ef".to_string(), WrapJoin::None),
        ]
    );
}

#[test]
fn wrapped_assistant_paragraph_copies_as_one_logical_line() {
    let body = "alpha beta gamma delta epsilon zeta eta theta iota kappa lambda";
    let tab = assistant_tab(body);
    let artifact = build_transcript_rows(&tab, 24);
    let rows = artifact.plain_rows();
    let first = rows
        .iter()
        .position(|row| !row.trim().is_empty())
        .expect("a paragraph row");
    let last = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .expect("a paragraph row");
    assert!(last > first, "the paragraph did not wrap: {rows:#?}");

    let selection = Selection {
        anchor: Some(Position::new(first, 0)),
        head: Some(Position::new(last, usize::MAX)),
        dragging: false,
    };
    let copied = selected_text(&rows, &artifact.row_joins(), &selection);

    let wide = build_transcript_rows(&tab, 200);
    let expected = wide
        .plain_rows()
        .into_iter()
        .find(|row| !row.trim().is_empty())
        .expect("unwrapped paragraph");
    assert_eq!(copied, expected);
}

#[test]
fn wrapped_user_prompt_copies_reconstructing_spaces() {
    let body = "please inspect the parser and explain why wrapping drops spaces";
    let mut tab = AgentTab::new("main", "main");
    tab.session_mut()
        .push_block(BlockKind::User, body.to_string());
    let artifact = build_transcript_rows(&tab, 24);
    let rows = artifact.plain_rows();
    let first = rows
        .iter()
        .position(|row| !row.trim().is_empty())
        .expect("a prompt row");
    let last = rows
        .iter()
        .rposition(|row| !row.trim().is_empty())
        .expect("a prompt row");
    assert!(last > first, "the prompt did not wrap: {rows:#?}");

    let selection = Selection {
        anchor: Some(Position::new(first, 0)),
        head: Some(Position::new(last, usize::MAX)),
        dragging: false,
    };
    let copied = selected_text(&rows, &artifact.row_joins(), &selection);
    assert_eq!(copied, body);
}

#[test]
fn code_block_rows_copy_with_real_newlines() {
    let body = "```rust\nfn one() {}\nfn two() {}\nfn three() {}\n```";
    let tab = assistant_tab(body);
    let artifact = build_transcript_rows(&tab, 80);
    let rows = artifact.plain_rows();
    let joins = artifact.row_joins();
    let code_rows: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| {
            row.contains("fn one()") || row.contains("fn two()") || row.contains("fn three()")
        })
        .map(|(index, _)| index)
        .collect();
    assert_eq!(code_rows.len(), 3, "{rows:#?}");
    for &index in &code_rows {
        assert_eq!(
            joins[index],
            WrapJoin::Hard,
            "row {index}: {:?}",
            rows[index]
        );
    }

    let first = code_rows[0];
    let last = *code_rows.last().unwrap();
    let selection = Selection {
        anchor: Some(Position::new(first, 0)),
        head: Some(Position::new(last, usize::MAX)),
        dragging: false,
    };
    let copied = selected_text(&rows, &joins, &selection);
    let lines: Vec<&str> = copied.lines().collect();
    assert_eq!(lines.len(), 3, "{copied:?}");
    assert!(lines[0].contains("fn one()"));
    assert!(lines[1].contains("fn two()"));
    assert!(lines[2].contains("fn three()"));
}

#[test]
fn tool_output_lines_copy_with_real_newlines() {
    let output = vec![
        "first output line".to_string(),
        "second output line".to_string(),
        "third output line".to_string(),
    ];
    let mut card =
        ToolCard::new("call-output", "cat file", 120).with_fixed_elapsed(Duration::from_secs(1));
    card.finish(outcome_with_lines(&output, 0));
    let mut tab = tool_tab(card);
    tab.session_mut().expand_call("call-output".to_string());

    let artifact = build_transcript_rows(&tab, 100);
    let rows = artifact.plain_rows();
    let joins = artifact.row_joins();
    let output_rows: Vec<usize> = rows
        .iter()
        .enumerate()
        .filter(|(_, row)| output.iter().any(|line| row.contains(line)))
        .map(|(index, _)| index)
        .collect();
    assert_eq!(output_rows.len(), 3, "{rows:#?}");
    for &index in &output_rows {
        assert_eq!(
            joins[index],
            WrapJoin::Hard,
            "row {index}: {:?}",
            rows[index]
        );
    }

    let first = output_rows[0];
    let last = *output_rows.last().unwrap();
    let selection = Selection {
        anchor: Some(Position::new(first, 0)),
        head: Some(Position::new(last, usize::MAX)),
        dragging: false,
    };
    let copied = selected_text(&rows, &joins, &selection);
    let lines: Vec<&str> = copied.lines().collect();
    assert_eq!(lines.len(), 3, "{copied:?}");
    assert!(lines[0].contains("first output line"));
    assert!(lines[1].contains("second output line"));
    assert!(lines[2].contains("third output line"));
}
