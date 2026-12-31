use super::*;
use crate::attachment::{Attachment, AttachmentOrigin};
use crate::tui::effects;
use ratatui::layout::Rect;

fn graphical_caps() -> effects::Capabilities {
    effects::Capabilities {
        kitty_graphics: true,
        ..effects::Capabilities::default()
    }
}

fn chrome_plans(chrome: &graphics::ChromeController) -> usize {
    chrome.layer().placement_count()
}

fn facts() -> PlanFacts {
    PlanFacts {
        layout: crate::tui::layout_with_chrome(
            Rect::new(0, 0, 120, 40),
            0,
            0,
            crate::tui::ShellMode::Chrome,
        ),
        viewport: Rect::new(0, 0, 120, 40),
        face_rect: None,
        overlay_open: false,
        overlay_card: None,
        active_tab: None,
        hovered_tab: None,
        composer_focused: true,
        composer_busy: false,
        rail_cards: vec![],
        zoom: None,
        inline_images: vec![],
        scroll: 0,
        main_inner: Rect::new(0, 0, 0, 0),
    }
}

fn attachment(id: &str, dir: &std::path::Path) -> Attachment {
    let path = dir.join(format!("{id}.png"));
    let mut cursor = std::io::Cursor::new(Vec::new());
    image::DynamicImage::ImageRgba8(image::RgbaImage::from_pixel(
        4,
        4,
        image::Rgba([1, 2, 3, 255]),
    ))
    .write_to(&mut cursor, image::ImageFormat::Png)
    .unwrap();
    let data = cursor.into_inner();
    std::fs::write(&path, &data).unwrap();
    Attachment {
        id: id.to_string(),
        mime: "image/png".to_string(),
        bytes: data.len(),
        width: 4,
        height: 4,
        path,
        origin: AttachmentOrigin::Paste,
        animated: false,
        note: None,
    }
}

fn inline_image(id: &str, dir: &std::path::Path) -> InlineImage {
    InlineImage {
        attachment: attachment(id, dir),
        top_row: 0,
        rows: 4,
        reserved_rows: 4,
        display_width: 10,
    }
}

fn recorder(caps: effects::Capabilities) -> effects::Effects {
    effects::Effects::new(
        Box::new(effects::RecordingSink::default()),
        caps,
        effects::active_test_pixel_mode(),
    )
}

#[test]
fn a_full_screen_clear_is_revalidated_and_flushed_in_the_same_frame() {
    let mut pixel = PixelChrome::new(graphical_caps());
    let frame_facts = facts();
    pixel.plan(frame_facts.clone());
    // The controller needs its debounce frames to place anything at all.
    pixel.plan(frame_facts.clone());
    pixel.plan(frame_facts);
    assert!(chrome_plans(pixel.chrome()) > 0, "chrome is placed");

    let before: Vec<_> = pixel
        .chrome()
        .layer()
        .placements()
        .map(|placement| placement.id)
        .collect();

    let mut effects = recorder(graphical_caps());
    // A resize clears the screen outside any plan: the same frame that
    // revalidates restores the surviving placements before flushing.
    pixel.note_full_screen_clear();
    pixel.revalidate_after_draw();
    pixel.finish_frame(&mut effects);
    let recorded = effects.recording_effects().unwrap().to_vec();
    assert!(
        recorded.iter().any(|effect| matches!(
            effect,
            effects::Effect::Graphics(effects::GraphicsEffect::Transmit { .. })
        )),
        "revalidation retransmits: {recorded:?}"
    );
    let after: Vec<_> = pixel
        .chrome()
        .layer()
        .placements()
        .map(|placement| placement.id)
        .collect();
    assert!(!before.is_empty(), "placements survived the clear");
    assert_ne!(before, after, "revalidation re-places with fresh ids");
}

#[test]
fn a_plan_for_a_different_viewport_schedules_the_same_revalidation() {
    let mut pixel = PixelChrome::new(graphical_caps());
    let facts = facts();
    pixel.plan(facts.clone());
    for _ in 0..2 {
        pixel.plan(facts.clone());
    }
    // ratatui's autoresize cleared the screen a frame before any resize
    // event: the plan for the new viewport must schedule the restore itself.
    let mut resized = facts.clone();
    resized.viewport = Rect::new(0, 0, 100, 40);
    let mut effects = recorder(graphical_caps());
    pixel.plan(resized);
    pixel.revalidate_after_draw();
    pixel.finish_frame(&mut effects);
    let recorded = effects.recording_effects().unwrap().to_vec();
    assert!(
        recorded.iter().any(|effect| matches!(
            effect,
            effects::Effect::Graphics(effects::GraphicsEffect::Transmit { .. })
        )),
        "the cleared viewport is restored: {recorded:?}"
    );
}

#[test]
fn text_only_capabilities_emit_no_chrome_or_inline_effects() {
    let dir = tempfile::tempdir().unwrap();
    let caps = effects::Capabilities::text_only();
    let mut pixel = PixelChrome::new(caps.clone());
    assert_eq!(pixel.pixel_mode(), effects::PixelMode::TextOnly);
    let mut facts = facts();
    facts.inline_images = vec![inline_image("text-only", dir.path())];
    pixel.plan(facts);
    let mut effects = recorder(caps);
    pixel.finish_frame(&mut effects);
    let recorded = effects.recording_effects().unwrap().to_vec();
    assert!(
        recorded
            .iter()
            .all(|effect| !matches!(effect, effects::Effect::Graphics(_))),
        "no pixel effects at all: {recorded:?}"
    );
    assert_eq!(chrome_plans(pixel.chrome()), 0);
    assert_eq!(pixel.inline_controller().placement_count(), 0);
}

#[test]
fn new_resolves_pixel_mode_from_capabilities() {
    assert_eq!(
        PixelChrome::new(graphical_caps()).pixel_mode(),
        effects::PixelMode::Active
    );
    let text_only = PixelChrome::new(effects::Capabilities::text_only());
    assert_eq!(text_only.pixel_mode(), effects::PixelMode::TextOnly);
    let mut pixel = PixelChrome::new(effects::Capabilities::text_only());
    pixel.set_capabilities(graphical_caps());
    assert_eq!(pixel.pixel_mode(), effects::PixelMode::Active);
    pixel.set_capabilities(effects::Capabilities::text_only());
    assert_eq!(pixel.pixel_mode(), effects::PixelMode::TextOnly);
}

#[test]
fn finish_frame_flushes_chrome_before_inline_effects() {
    let dir = tempfile::tempdir().unwrap();
    let mut pixel = PixelChrome::new(graphical_caps());
    // Settle the chrome so both controllers hold pending effects.
    let settled = facts();
    for _ in 0..3 {
        pixel.plan(settled.clone());
    }
    let mut facts = facts();
    facts.inline_images = vec![inline_image("ordered", dir.path())];
    facts.main_inner = Rect::new(0, 0, 40, 20);
    pixel.plan(facts);

    let mut effects = recorder(graphical_caps());
    pixel.finish_frame(&mut effects);
    let recorded = effects.recording_effects().unwrap().to_vec();
    let mut inline_place_index = None;
    for (index, effect) in recorded.iter().enumerate() {
        if matches!(
            effect,
            effects::Effect::Graphics(effects::GraphicsEffect::Place { z: 0, .. })
        ) {
            inline_place_index = Some(index);
        }
    }
    let inline_index = inline_place_index.expect("inline effects were emitted");
    assert!(
        recorded[..inline_index].iter().any(|effect| matches!(
            effect,
            effects::Effect::Graphics(effects::GraphicsEffect::Transmit { .. })
        )),
        "chrome effects precede the inline placement: {recorded:?}"
    );
}

#[test]
fn missing_cell_size_falls_back_once_for_both_controllers() {
    // Capabilities without a reported cell size: the single fallback in the
    // pixel module feeds both controllers, so their scales cannot disagree.
    let mut pixel = PixelChrome::new(effects::Capabilities {
        kitty_graphics: true,
        cell_size: None,
        ..effects::Capabilities::default()
    });
    pixel.plan(facts());
    assert_eq!(pixel.chrome().cell_size(), graphics::DEFAULT_CELL_SIZE);
    assert_eq!(
        pixel.inline_controller().cell_size(),
        graphics::DEFAULT_CELL_SIZE
    );

    let mut pixel = PixelChrome::new(effects::Capabilities {
        kitty_graphics: true,
        cell_size: Some(effects::CellSize {
            width: 9,
            height: 18,
        }),
        ..effects::Capabilities::default()
    });
    pixel.plan(facts());
    assert_eq!(pixel.chrome().cell_size().width, 9);
    assert_eq!(pixel.inline_controller().cell_size().height, 18);
}
