
use super::*;
use crate::tui::effects::{
    active_test_pixel_mode as active_mode, text_test_pixel_mode as text_mode, Capabilities,
    RecordingSink,
};

fn key(name: &str) -> GraphicKey {
    GraphicKey::new(name)
}

fn absolute(x: u16, y: u16, w: u16, h: u16) -> PlacementMode {
    PlacementMode::Absolute { x, y, w, h }
}

fn graphical_caps() -> Capabilities {
    Capabilities {
        kitty_graphics: true,
        ..Capabilities::default()
    }
}

fn graphics_text(effect: &GraphicsEffect) -> String {
    crate::tui::effects::sequence_for(
        &Effect::Graphics(effect.clone()),
        &graphical_caps(),
        active_mode(),
    )
    .unwrap_or_default()
}

fn spec(width: u16, height: u16) -> ChromeSpec {
    ChromeSpec {
        viewport: Rect::new(0, 0, 120, 40),
        surfaces: vec![ChromeSurface {
            key: key(CHROME_TRUST_KEY),
            rect: Rect::new(80, 1, width, height),
            z: -1,
            radius_px: 10,
            inset_px: 3,
            bleed_x: 2,
            bleed_y: 1,
            fill: Rgba::new(10, 20, 30, 255),
            gradient: None,
            border: Rgba::new(40, 50, 60, 255),
            border_gradient: None,
            shadow: Some(Shadow {
                dx: 2,
                dy: 3,
                blur: 6,
                color: Rgba::new(0, 0, 0, 150),
            }),
            ambient_shadow: None,
            glow: None,
            clip: None,
            glow_clip: None,
            rim: None,
        }],
    }
}

#[test]
fn place_reuses_identity_for_identical_bytes() {
    let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
    let first = layer
        .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"same")
        .clone();
    let first_effects = layer.take_effects();
    assert_eq!(first_effects.len(), 2, "transmit + place");

    let second = layer
        .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"same")
        .clone();
    assert_eq!(first.id, second.id, "same bytes reuse the image id");
    assert!(
        layer.take_effects().is_empty(),
        "nothing is retransmitted or replaced"
    );
}

#[test]
fn changed_bytes_allocate_a_new_id_and_retransmit() {
    let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
    let first = layer
        .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"one")
        .clone();
    layer.take_effects();

    let second = layer
        .place(key("chrome:trust"), -1, absolute(0, 0, 4, 2), b"two")
        .clone();
    assert_ne!(first.id, second.id);
    let effects = layer.take_effects();
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::Graphics(g) if graphics_text(g).contains(&format!(
                "a=d,d=i,i={}",
                first.id.0
            ))
        )),
        "old image is deleted: {effects:?}"
    );
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::Graphics(g) if graphics_text(g).contains("a=t,f=100")
        )),
        "new asset is transmitted: {effects:?}"
    );
    assert!(
        effects.iter().any(|effect| matches!(
            effect,
            Effect::Graphics(g) if graphics_text(g).contains(&format!(
                "a=p,i={}",
                second.id.0
            ))
        )),
        "new placement is emitted: {effects:?}"
    );
}

#[test]
fn layers_sharing_an_allocator_allocate_disjoint_image_ids() {
    let ids = ImageIdAllocator::new();
    let mut chrome = GraphicsLayer::with_allocator(DEFAULT_BUDGET_BYTES, ids.clone());
    let mut inline = GraphicsLayer::with_allocator(DEFAULT_BUDGET_BYTES, ids.clone());

    let chrome_id = chrome
        .place(key(CHROME_TRUST_KEY), -1, absolute(0, 0, 4, 2), b"chrome")
        .id;
    let inline_id = inline
        .place(key("img:one@4x2"), 0, absolute(0, 10, 4, 2), b"inline")
        .id;
    assert_ne!(
        chrome_id, inline_id,
        "chrome and inline images must never share a terminal image id"
    );

    // Deleting one layer's asset must not let the shared allocator hand the
    // same id to the other layer.
    chrome.remove(&key(CHROME_TRUST_KEY));
    let next_inline = inline
        .place(key("img:two@4x2"), 0, absolute(0, 12, 4, 2), b"inline two")
        .id;
    assert_ne!(next_inline, inline_id);
    assert_ne!(next_inline, chrome_id);

    let next_chrome = chrome
        .place(
            key(CHROME_BACKDROP_KEY),
            -10,
            absolute(0, 0, 4, 2),
            b"backdrop",
        )
        .id;
    assert_ne!(next_chrome, chrome_id);
    assert_ne!(next_chrome, inline_id);
    assert_ne!(next_chrome, next_inline);
}

#[test]
fn revalidate_replaces_every_survivor_with_a_fresh_id_and_retransmits() {
    let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
    let main = layer
        .place(key(CHROME_MAIN_KEY), -6, absolute(0, 4, 20, 10), b"main")
        .clone();
    let top = layer
        .place(key(CHROME_TOP_KEY), -5, absolute(0, 0, 20, 4), b"top")
        .clone();
    layer.take_effects();

    // A full-screen clear frees the terminal's image data, so every id
    // the layer cached is dead. Revalidation must retransmit each PNG
    // under a fresh id and re-place it, in back-to-front order.
    layer.revalidate_with(|key| match key.0.as_str() {
        CHROME_MAIN_KEY => Some(b"main".to_vec()),
        CHROME_TOP_KEY => Some(b"top".to_vec()),
        _ => None,
    });
    let effects = layer.take_effects();

    let transmits: Vec<u32> = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Graphics(GraphicsEffect::Transmit { id, .. }) => Some(*id),
            _ => None,
        })
        .collect();
    assert_eq!(
        transmits.len(),
        2,
        "every survivor retransmits its bytes: {effects:?}"
    );
    let places: Vec<(u32, i32, GraphicsPlacement)> = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Graphics(GraphicsEffect::Place { id, z, mode }) => Some((*id, *z, *mode)),
            _ => None,
        })
        .collect();
    assert_eq!(places.len(), 2, "every survivor is re-placed: {effects:?}");
    assert_eq!(places[0].1, -6, "the back card is placed first");
    assert_eq!(places[1].1, -5);
    assert_ne!(places[0].0, main.id.0, "the dead id is not reused");
    assert_ne!(places[1].0, top.id.0, "the dead id is not reused");
    assert_eq!(
        transmits,
        vec![places[0].0, places[1].0],
        "each fresh id carries its own transmission"
    );
    assert_eq!(layer.placement_count(), 2, "revalidation loses no state");
    assert!(layer.take_effects().is_empty(), "effects are drained");
}

#[test]
fn ordered_placements_sort_by_z_then_id() {
    let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
    layer.place(key("front"), 5, absolute(0, 0, 2, 1), b"front");
    layer.place(key("back"), -2, absolute(0, 1, 2, 1), b"back");
    let ordered = layer.ordered_placements();
    assert_eq!(ordered[0].key, key("back"));
    assert_eq!(ordered[0].z, -2);
    assert_eq!(ordered[1].key, key("front"));
    assert_eq!(ordered[1].z, 5);
}

#[test]
fn retain_visible_culls_offscreen_placements() {
    let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
    let visible = layer
        .place(key("visible"), -1, absolute(0, 2, 4, 2), b"visible")
        .clone();
    let hidden = layer
        .place(key("hidden"), -1, absolute(0, 30, 4, 2), b"hidden")
        .clone();
    layer.take_effects();

    layer.retain_visible(0..10);
    let keys: Vec<&GraphicKey> = layer.placements().map(|placement| &placement.key).collect();
    assert_eq!(keys, vec![&key("visible")]);
    let effects = layer.take_effects();
    assert_eq!(effects.len(), 1);
    assert!(matches!(
        &effects[0],
        Effect::Graphics(g)
            if graphics_text(g).contains(&format!("a=d,d=p,i={}", hidden.id.0))
    ));
    // The culled asset stays cached for reuse.
    assert_eq!(layer.cached_bytes(), b"visible".len() + b"hidden".len());
    assert_eq!(
        layer
            .place(key("visible"), -1, absolute(0, 2, 4, 2), b"visible")
            .id,
        visible.id
    );
}

#[test]
fn clear_and_remove_are_idempotent() {
    let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
    layer.place(key("a"), -1, absolute(0, 0, 2, 2), b"a");
    layer.place(key("b"), -1, absolute(0, 2, 2, 2), b"b");
    layer.take_effects();

    layer.clear();
    let first = layer.take_effects();
    assert_eq!(first.len(), 2, "one delete per transmitted image");
    layer.clear();
    assert!(layer.take_effects().is_empty());
    assert_eq!(layer.placement_count(), 0);
    assert_eq!(layer.cached_bytes(), 0);

    layer.remove(&key("missing"));
    assert!(layer.take_effects().is_empty());
}

#[test]
fn cache_is_bounded() {
    let budget = 8;
    let mut layer = GraphicsLayer::new(budget);
    layer.place(key("a"), -1, absolute(0, 0, 1, 1), b"1234");
    layer.place(key("b"), -1, absolute(0, 1, 1, 1), b"5678");
    layer.place(key("c"), -1, absolute(0, 2, 1, 1), b"9012");
    assert!(layer.cached_bytes() <= budget, "{}", layer.cached_bytes());
}

#[test]
fn placement_mode_change_reuses_the_image_but_replaces_the_placement() {
    let mut layer = GraphicsLayer::new(DEFAULT_BUDGET_BYTES);
    let first = layer
        .place(key("a"), -1, absolute(0, 0, 2, 2), b"asset")
        .clone();
    layer.take_effects();

    let moved = layer
        .place(key("a"), -1, absolute(4, 5, 2, 2), b"asset")
        .clone();
    assert_eq!(first.id, moved.id);
    let effects = layer.take_effects();
    assert_eq!(effects.len(), 1, "only a new placement");
    assert!(matches!(
        &effects[0],
        Effect::Graphics(g)
            if graphics_text(g).contains("a=p") && graphics_text(g).contains("\x1b[6;5H")
    ));
}

#[test]
fn transmission_is_chunked_with_quiet_replies() {
    let effect = Effect::Graphics(GraphicsEffect::Transmit {
        id: 7,
        png: vec![0u8; 6000],
    });
    let joined =
        crate::tui::effects::sequence_for(&effect, &graphical_caps(), active_mode()).unwrap();
    let sequences: Vec<&str> = joined
        .split_inclusive("\x1b\\")
        .filter(|part| !part.is_empty())
        .collect();
    assert!(sequences.len() > 1, "large assets are chunked");
    assert!(sequences[0].contains("a=t,f=100,i=7,q=2,m=1;"));
    assert!(sequences.last().unwrap().contains("m=0;"));
    for sequence in &sequences {
        assert!(sequence.starts_with("\x1b_G"));
        assert!(sequence.ends_with("\x1b\\"));
        let payload = sequence
            .split_once(';')
            .and_then(|(_, rest)| rest.strip_suffix("\x1b\\"))
            .unwrap();
        assert!(
            payload.len() <= crate::tui::effects::GRAPHICS_CHUNK_BYTES,
            "chunk too large"
        );
    }
}

#[test]
fn placement_sequences_are_behind_text_and_do_not_move_the_cursor() {
    let effect = Effect::Graphics(GraphicsEffect::Place {
        id: 3,
        z: -1,
        mode: absolute(20, 10, 30, 8).to_graphics(),
    });
    let sequence =
        crate::tui::effects::sequence_for(&effect, &graphical_caps(), active_mode()).unwrap();
    assert!(
        sequence.contains("\x1b[11;21H"),
        "moves to the cell: {sequence}"
    );
    assert!(sequence.contains("a=p,i=3,p=1,z=-1,q=2,C=1,c=30,r=8"));
    assert!(sequence.starts_with("\x1b7"), "saves cursor");
    assert!(sequence.ends_with("\x1b8"), "restores cursor");
}

#[test]
fn sliced_placement_crops_the_source_rectangle() {
    let mode = PlacementMode::Sliced {
        x: 4,
        y: 6,
        w: 20,
        h: 3,
        source: SourceRect {
            x: 0,
            y: 120,
            w: 400,
            h: 60,
        },
    };
    let effect = Effect::Graphics(GraphicsEffect::Place {
        id: 5,
        z: 0,
        mode: mode.to_graphics(),
    });
    let sequence =
        crate::tui::effects::sequence_for(&effect, &graphical_caps(), active_mode()).unwrap();
    assert!(
        sequence.contains("\x1b[7;5H"),
        "moves to the cell: {sequence}"
    );
    assert!(
        sequence.contains("a=p,i=5,p=1,z=0,q=2,C=1,x=0,y=120,w=400,h=60,c=20,r=3"),
        "{sequence}"
    );
    assert_eq!(mode.row_range(), 6..9);
}

#[test]
fn delete_and_clear_sequences_are_quiet() {
    let delete = Effect::Graphics(GraphicsEffect::Delete { id: 9 });
    assert_eq!(
        crate::tui::effects::sequence_for(&delete, &graphical_caps(), active_mode()).as_deref(),
        Some("\x1b_Ga=d,d=i,i=9,q=2\x1b\\")
    );
}

#[test]
fn face_placement_uses_the_shared_layer_and_falls_back_to_text() {
    let mut controller = ChromeController::default();
    let rect = Rect::new(80, 2, 20, 8);

    controller.update_face(Some(rect), text_mode());
    assert!(
        controller.take_effects().is_empty(),
        "text-only terminals never plan a pixel face"
    );
    assert!(controller
        .layer()
        .placements()
        .all(|placement| placement.key.0 != CHROME_FACE_KEY));

    controller.update_face(Some(rect), active_mode());
    let face = controller
        .layer()
        .placements()
        .find(|placement| placement.key.0 == CHROME_FACE_KEY)
        .cloned()
        .expect("graphical profile places the face");
    let (w, h) = fit_cells(
        crate::assets::FACE_WIDTH,
        crate::assets::FACE_HEIGHT,
        rect.width,
        rect.height,
        DEFAULT_CELL_SIZE,
    );
    assert_eq!(
        face.mode,
        PlacementMode::Absolute {
            x: rect.x + (rect.width - w) / 2,
            y: rect.y + (rect.height - h) / 2,
            w,
            h,
        }
    );
    assert!(face.z < 0, "the face stays behind ordinary text");
    let effects = controller.take_effects();
    assert!(
        effects.iter().any(|effect| match effect {
            Effect::Graphics(g) => graphics_text(g).contains("a=t,f=100"),
            _ => false,
        }),
        "the face PNG is transmitted through the effects seam: {effects:?}"
    );
    assert!(effects.iter().any(|effect| matches!(
        effect,
        Effect::Graphics(GraphicsEffect::Place {
            z,
            mode: GraphicsPlacement::Absolute { .. },
            ..
        }) if *z == -3
    )));

    // Re-planning the same rectangle reuses the id and emits nothing.
    controller.take_effects();
    controller.update_face(Some(rect), active_mode());
    assert!(controller.take_effects().is_empty());

    // Losing graphics removes the placement; the text fallback takes over.
    controller.update_face(None, active_mode());
    assert!(controller
        .layer()
        .placements()
        .all(|placement| placement.key.0 != CHROME_FACE_KEY));
    assert!(controller.take_effects().iter().any(|effect| matches!(
        effect,
        Effect::Graphics(GraphicsEffect::DeletePlacement { .. })
            | Effect::Graphics(GraphicsEffect::Delete { .. })
    )));
}

#[test]
fn face_placement_fits_the_portrait_without_stretching_it() {
    let mut controller = ChromeController::default();
    // A wide, short reservation was the stretched case: the old code
    // filled it edge to edge, distorting the portrait horizontally.
    let rect = Rect::new(80, 2, 24, 8);
    controller.update_face(Some(rect), active_mode());
    let face = controller
        .layer()
        .placements()
        .find(|placement| placement.key.0 == CHROME_FACE_KEY)
        .cloned()
        .expect("graphical profile places the face");
    let PlacementMode::Absolute { x, y, w, h } = face.mode else {
        panic!("face uses an absolute placement: {:?}", face.mode);
    };

    assert!(w < rect.width, "the face must not fill the rail width: {w}");
    assert_eq!(h, rect.height, "the portrait fills the reserved height");

    let image_aspect = f64::from(crate::assets::FACE_WIDTH) / f64::from(crate::assets::FACE_HEIGHT);
    let cell = DEFAULT_CELL_SIZE;
    let displayed_aspect =
        f64::from(w) * f64::from(cell.width) / (f64::from(h) * f64::from(cell.height));
    assert!(
        (displayed_aspect - image_aspect).abs() < 0.1,
        "cell rectangle keeps the portrait aspect: {displayed_aspect} vs {image_aspect}"
    );

    assert_eq!(x, rect.x + (rect.width - w) / 2, "centred horizontally");
    assert_eq!(y, rect.y + (rect.height - h) / 2, "centred vertically");
}

#[test]
fn chrome_controller_consumes_resolved_pixel_mode() {
    let caps = graphical_caps();
    let active = crate::tui::effects::PixelMode::resolve(crate::config::GraphicsMode::Auto, &caps);
    let policy_off =
        crate::tui::effects::PixelMode::resolve(crate::config::GraphicsMode::Off, &caps);
    let rect = Rect::new(80, 2, 20, 8);

    let mut controller = ChromeController::default();
    controller.update(Some(spec(40, 20)), policy_off);
    controller.update(Some(spec(40, 20)), policy_off);
    controller.update_face(Some(rect), policy_off);
    assert_eq!(
        controller.layer().placement_count(),
        0,
        "resolved TextOnly suppresses chrome even on capable caps"
    );
    assert!(
        controller
            .layer()
            .placements()
            .all(|placement| placement.key.0 != CHROME_FACE_KEY),
        "resolved TextOnly suppresses the face even on capable caps"
    );

    controller.update(Some(spec(40, 20)), active);
    controller.update(Some(spec(40, 20)), active);
    controller.update_face(Some(rect), active);
    assert_eq!(controller.layer().placement_count(), 2);
    assert!(controller
        .layer()
        .placements()
        .any(|placement| placement.key.0 == CHROME_FACE_KEY));
}

#[test]
fn chrome_controller_no_ops_when_graphics_are_unusable() {
    let mut controller = ChromeController::default();
    controller.update(Some(spec(40, 20)), text_mode());
    assert_eq!(controller.layer().placement_count(), 0);
    assert!(controller.take_effects().is_empty());

    controller.update(Some(spec(40, 20)), active_mode());
    assert_eq!(controller.layer().placement_count(), 0, "debounce");
    controller.update(Some(spec(40, 20)), active_mode());
    assert_eq!(controller.layer().placement_count(), 1);
    assert!(!controller.take_effects().is_empty());

    // Going text-only removes the placement without emitting pixel work
    // through the controller (the effects seam handles global cleanup).
    controller.update(Some(spec(40, 20)), text_mode());
    assert_eq!(controller.layer().placement_count(), 0);
}

#[test]
fn chrome_controller_revalidates_every_placement_with_fresh_transmissions() {
    let mut controller = ChromeController::default();
    // Nothing placed yet: a clear has nothing to restore.
    controller.revalidate();
    assert!(controller.take_effects().is_empty());

    controller.update(Some(spec(40, 20)), active_mode());
    controller.update(Some(spec(40, 20)), active_mode());
    assert!(controller.is_applied());
    controller.take_effects();
    let applied: Vec<(i32, crate::tui::effects::GraphicsPlacement)> = controller
        .layer()
        .ordered_placements()
        .into_iter()
        .map(|placement| (placement.z, placement.mode.to_graphics()))
        .collect();

    // The screen was cleared and the clear freed the image data, so the
    // controller restores the plan with fresh ids and retransmitted PNGs.
    controller.revalidate();
    let effects = controller.take_effects();
    let places: Vec<(i32, crate::tui::effects::GraphicsPlacement)> = effects
        .iter()
        .filter_map(|effect| match effect {
            Effect::Graphics(GraphicsEffect::Place { z, mode, .. }) => Some((*z, *mode)),
            _ => None,
        })
        .collect();
    assert_eq!(places, applied, "the applied plan is re-placed");
    assert_eq!(
        places.len(),
        effects
            .iter()
            .filter(|effect| matches!(effect, Effect::Graphics(GraphicsEffect::Transmit { .. })))
            .count(),
        "every restored surface retransmits its bytes"
    );

    // Once hidden there are no placements, so a clear re-places nothing.
    controller.update(None, active_mode());
    controller.take_effects();
    controller.revalidate();
    assert!(controller.take_effects().is_empty());
}

/// A full-screen clear is assumed to remove every image, so revalidation
/// re-places every placement — including one whose rectangle the resize
/// already replaced. Filtering on "still fits the viewport" would drop the
/// surfaces the controller believes did not move, which is exactly what the
/// resize clear removes from the terminal.
#[test]
fn chrome_controller_revalidates_a_plan_the_resize_made_stale() {
    let mut controller = ChromeController::default();
    controller.update(Some(spec(40, 20)), active_mode());
    controller.update(Some(spec(40, 20)), active_mode());
    assert!(controller.is_applied());
    controller.take_effects();

    // The card now overflows a resized viewport, yet the terminal lost it
    // in the clear, so it comes back at the rectangle it had — with a
    // fresh id and a retransmitted PNG, because the clear freed the data.
    controller.revalidate();
    let effects = controller.take_effects();
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Graphics(GraphicsEffect::Transmit { .. }))),
        "a stale rectangle retransmits after the clear: {effects:?}"
    );
    assert!(
        effects
            .iter()
            .any(|effect| matches!(effect, Effect::Graphics(GraphicsEffect::Place { .. }))),
        "a stale rectangle is still re-placed after the clear: {effects:?}"
    );
}

#[test]
fn geometry_change_replaces_only_changed_surfaces_and_keeps_caches() {
    let mut controller = ChromeController::default();
    let palette = ChromePalette::brand();
    let first_layout = desk_layout(120, 40);
    let first = plan_shell_chrome_with(
        &first_layout,
        palette,
        ShellChromeHints {
            active_tab: Some(Rect::new(
                first_layout.top_rail.x + 2,
                first_layout.top_rail.y,
                12,
                1,
            )),
            ..ShellChromeHints::default()
        },
    );
    controller.update(Some(first.clone()), active_mode());
    controller.update(Some(first.clone()), active_mode());
    assert!(controller.is_applied());
    controller.take_effects();

    let id_of = |controller: &ChromeController, key: &str| {
        controller
            .layer()
            .placements()
            .find(|placement| placement.key.0 == key)
            .map(|placement| placement.id)
            .unwrap_or_else(|| panic!("missing placement {key}"))
    };
    let backdrop_id = id_of(&controller, CHROME_BACKDROP_KEY);
    let top_id = id_of(&controller, CHROME_TOP_KEY);
    let pill_id = id_of(&controller, CHROME_ACTIVE_TAB_KEY);
    let main_id = id_of(&controller, CHROME_MAIN_KEY);

    // Growing the composer shrinks the main card and moves the composer.
    let second_layout = crate::tui::layout_with_desk(Rect::new(0, 0, 120, 40), 4, 0, true);
    let second = plan_shell_chrome_with(
        &second_layout,
        palette,
        ShellChromeHints {
            active_tab: Some(Rect::new(
                second_layout.top_rail.x + 2,
                second_layout.top_rail.y,
                12,
                1,
            )),
            ..ShellChromeHints::default()
        },
    );
    controller.update(Some(second.clone()), active_mode());
    assert!(!controller.is_applied(), "the resized plan debounces");
    let invalidated = controller.take_effects();
    assert!(
        !invalidated.iter().any(|effect| match effect {
            Effect::Graphics(GraphicsEffect::Delete { id })
            | Effect::Graphics(GraphicsEffect::DeletePlacement { id }) => {
                *id == backdrop_id.0 || *id == top_id.0 || *id == pill_id.0
            }
            _ => false,
        }),
        "unchanged surfaces are never removed: {invalidated:?}"
    );
    assert!(
        invalidated.iter().any(|effect| matches!(
            effect,
            Effect::Graphics(GraphicsEffect::DeletePlacement { id }) if *id == main_id.0
        )),
        "the changed main card is removed immediately: {invalidated:?}"
    );
    assert_eq!(id_of(&controller, CHROME_BACKDROP_KEY), backdrop_id);
    assert_eq!(id_of(&controller, CHROME_TOP_KEY), top_id);
    assert_eq!(id_of(&controller, CHROME_ACTIVE_TAB_KEY), pill_id);

    controller.update(Some(second.clone()), active_mode());
    assert!(controller.is_applied());
    let applied = controller.take_effects();
    assert_eq!(id_of(&controller, CHROME_BACKDROP_KEY), backdrop_id);
    assert_eq!(id_of(&controller, CHROME_TOP_KEY), top_id);
    assert_eq!(id_of(&controller, CHROME_ACTIVE_TAB_KEY), pill_id);
    assert_ne!(
        id_of(&controller, CHROME_MAIN_KEY),
        main_id,
        "the changed card gets fresh pixels"
    );
    let transmits = applied
        .iter()
        .filter(|effect| matches!(effect, Effect::Graphics(GraphicsEffect::Transmit { .. })))
        .count();
    assert_eq!(
        transmits, 3,
        "only main, trust, and composer retransmit: {applied:?}"
    );
}

#[test]
fn chrome_controller_debounces_resizes_and_clears_on_hide() {
    let mut controller = ChromeController::default();
    controller.update(Some(spec(40, 20)), active_mode());
    controller.update(Some(spec(40, 20)), active_mode());
    assert!(controller.is_applied());
    let first = controller.take_effects();
    assert!(!first.is_empty());

    // A new size clears the old card immediately and waits.
    controller.update(Some(spec(42, 20)), active_mode());
    assert!(!controller.is_applied());
    let cleared = controller.take_effects();
    assert!(
        cleared.iter().all(
            |effect| matches!(effect, Effect::Graphics(g) if graphics_text(g).contains("a=d"))
        ),
        "{cleared:?}"
    );
    controller.update(Some(spec(42, 20)), active_mode());
    assert!(controller.is_applied());

    // Hiding (tab switch/overlay) removes every placement.
    controller.update(None, active_mode());
    assert_eq!(controller.layer().placement_count(), 0);
    assert!(!controller.take_effects().is_empty());
}

fn keys(spec: &ChromeSpec) -> Vec<&str> {
    spec.surfaces
        .iter()
        .map(|surface| surface.key.0.as_str())
        .collect()
}

fn surface<'a>(spec: &'a ChromeSpec, name: &str) -> &'a ChromeSurface {
    spec.surfaces
        .iter()
        .find(|surface| surface.key.0 == name)
        .unwrap_or_else(|| panic!("missing {name}: {:?}", keys(spec)))
}

/// The pixel-chrome layout: desk margin enabled, matching what a
/// graphical terminal at this size renders.
fn desk_layout(width: u16, height: u16) -> crate::tui::LayoutAreas {
    crate::tui::layout_with_desk(Rect::new(0, 0, width, height), 3, 0, true)
}

#[test]
fn shell_plan_covers_every_surface_and_keeps_cards_behind_text() {
    let layout = desk_layout(120, 40);
    let spec = plan_shell_chrome(&layout, ChromePalette::brand());

    assert_eq!(
        keys(&spec),
        vec![
            CHROME_BACKDROP_KEY,
            CHROME_TOP_KEY,
            CHROME_MAIN_KEY,
            CHROME_TRUST_KEY,
            CHROME_COMPOSER_KEY,
        ]
    );
    assert_eq!(surface(&spec, CHROME_BACKDROP_KEY).rect, layout.viewport);
    assert_eq!(
        spec.viewport, layout.viewport,
        "shadows clip to the full viewport, desk margin included"
    );
    assert_eq!(surface(&spec, CHROME_TOP_KEY).rect, layout.top_rail);
    assert_eq!(surface(&spec, CHROME_MAIN_KEY).rect, layout.main);
    assert_eq!(surface(&spec, CHROME_TRUST_KEY).rect, layout.trust);
    assert_eq!(
        surface(&spec, CHROME_COMPOSER_KEY).rect,
        layout.composer_input
    );
    for surface in &spec.surfaces {
        assert!(surface.z < 0, "chrome sits behind text: {surface:?}");
    }
    let main_z = surface(&spec, CHROME_MAIN_KEY).z;
    for adjacent in [CHROME_TOP_KEY, CHROME_TRUST_KEY, CHROME_COMPOSER_KEY] {
        assert!(
            surface(&spec, adjacent).z > main_z,
            "{adjacent} must paint over the main window's shadow bleed"
        );
    }
    assert!(surface(&spec, CHROME_BACKDROP_KEY).gradient.is_some());
    assert!(surface(&spec, CHROME_TRUST_KEY).shadow.is_some());
    assert!(
        surface(&spec, CHROME_MAIN_KEY).border_gradient.is_some(),
        "card borders carry the static brand gradient"
    );
    assert!(
        surface(&spec, CHROME_MAIN_KEY).ambient_shadow.is_some(),
        "cards carry a soft ambient shadow"
    );
    assert!(
        surface(&spec, CHROME_MAIN_KEY).bleed_x > 0,
        "cards reserve pixels for the shadow bleed"
    );
    assert!(
        surface(&spec, CHROME_COMPOSER_KEY).rim.is_some(),
        "the composer carries the single accent rim"
    );
}

#[test]
fn every_card_carries_a_one_pixel_top_rim() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let cards = vec![RailCard {
        key: "rail:posture",
        rect: Rect::new(
            layout.trust.x + 1,
            layout.trust.y + 1,
            layout.trust.width - 2,
            4,
        ),
        accent: Rgba::from_color(theme::HEALTHY).unwrap(),
    }];
    let spec = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            rail_cards: cards,
            ..ShellChromeHints::default()
        },
    );
    for key in [
        CHROME_TOP_KEY,
        CHROME_MAIN_KEY,
        CHROME_TRUST_KEY,
        "rail:posture",
    ] {
        let card = surface(&spec, key);
        assert_eq!(
            card.rim,
            Some(palette.rim),
            "{key} carries the steel top rim"
        );
    }
    assert!(
        surface(&spec, CHROME_COMPOSER_KEY).rim.is_some(),
        "the composer keeps its accent rim"
    );
    assert!(
        palette.rim.a > 0 && palette.rim.a < 255,
        "the rim is a reduced-alpha steel highlight"
    );
}

#[test]
fn shell_cards_cast_the_same_shadow() {
    let layout = desk_layout(120, 40);
    let spec = plan_shell_chrome(&layout, ChromePalette::brand());
    let main = surface(&spec, CHROME_MAIN_KEY);
    let trust = surface(&spec, CHROME_TRUST_KEY);
    let composer = surface(&spec, CHROME_COMPOSER_KEY);
    for (name, card) in [("trust", trust), ("composer", composer)] {
        assert_eq!(
            card.shadow, main.shadow,
            "the {name} contact shadow matches the main window"
        );
        assert_eq!(
            card.ambient_shadow, main.ambient_shadow,
            "the {name} ambient shadow matches the main window"
        );
    }
}

#[test]
fn desk_margin_lets_card_shadows_fade_horizontally() {
    let layout = desk_layout(120, 40);
    let spec = plan_shell_chrome(&layout, ChromePalette::brand());
    for key in [
        CHROME_TOP_KEY,
        CHROME_MAIN_KEY,
        CHROME_TRUST_KEY,
        CHROME_COMPOSER_KEY,
    ] {
        let card = surface(&spec, key);
        let canvas = card.canvas_rect(spec.viewport);
        assert!(
            canvas.x < card.rect.x,
            "{key} shadow fades on the left: {canvas:?} vs {:?}",
            card.rect
        );
        assert!(
            canvas.right() > card.rect.right(),
            "{key} shadow fades on the right: {canvas:?} vs {:?}",
            card.rect
        );
    }
    let rail = surface(&spec, CHROME_TOP_KEY);
    assert_eq!(
        rail.canvas_rect(spec.viewport).y,
        spec.viewport.y,
        "the rail sits on the top edge, so its shadow is clipped there"
    );
    let composer = surface(&spec, CHROME_COMPOSER_KEY);
    assert_eq!(
        composer.canvas_rect(spec.viewport).bottom(),
        spec.viewport.bottom(),
        "the composer sits on the bottom edge, so its shadow is clipped there"
    );
}

#[test]
fn active_tab_pill_and_composer_focus_stay_quiet() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let plain = plan_shell_chrome(&layout, palette);
    assert!(
        !keys(&plain).contains(&CHROME_ACTIVE_TAB_KEY),
        "an idle plan without hints has no active pill"
    );
    assert!(surface(&plain, CHROME_COMPOSER_KEY).glow.is_none());

    let tab = Rect::new(3, layout.top_rail.y, 12, 1);
    let active = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            active_tab: Some(tab),
            hovered_tab: None,
            composer_focused: true,
            composer_busy: false,
            ..ShellChromeHints::default()
        },
    );
    let pill = surface(&active, CHROME_ACTIVE_TAB_KEY);
    assert_eq!(pill.rect.y, layout.top_rail.y);
    assert_eq!(pill.rect.x, 2, "the pill pads one column each side");
    assert_eq!(pill.rect.width, 14);
    assert!(pill.z > surface(&active, CHROME_TOP_KEY).z);
    assert!(pill.z < 0, "even the pill stays behind text");
    assert!(
        pill.glow.is_none(),
        "the active tab is marked by its tinted fill and border, not a halo"
    );
    assert!(pill.rim.is_some());

    let focused = surface(&active, CHROME_COMPOSER_KEY);
    assert!(focused.glow.is_none(), "focus never lights a halo");
    let plain_rim = surface(&plain, CHROME_COMPOSER_KEY).rim.unwrap().a;
    assert!(focused.rim.unwrap().a > plain_rim);

    let main = surface(&active, CHROME_MAIN_KEY);
    assert!(
        main.glow.is_none(),
        "the main card stays quiet even with the landing page up"
    );
    assert!(main.rim.is_some());
}

fn channel_sum(color: Rgba) -> u32 {
    u32::from(color.r) + u32::from(color.g) + u32::from(color.b)
}

#[test]
fn composer_matches_the_other_shell_cards() {
    let layout = desk_layout(120, 40);
    let spec = plan_shell_chrome(&layout, ChromePalette::brand());
    let main = surface(&spec, CHROME_MAIN_KEY);
    let composer = surface(&spec, CHROME_COMPOSER_KEY);
    assert_eq!(
        (
            composer.fill,
            composer.gradient,
            composer.border,
            composer.border_gradient
        ),
        (main.fill, main.gradient, main.border, main.border_gradient),
        "the composer shares the main window's surface and border ladder"
    );
    assert!(
        composer.glow.is_none(),
        "the composer never outshines the other cards"
    );
}

#[test]
fn rail_light_is_clipped_to_the_quiet_gutter() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let active = Rect::new(
        layout.top_rail.x + 2,
        layout.top_rail.y,
        16,
        layout.top_rail.height,
    );
    let hover = Rect::new(
        layout.top_rail.x + 22,
        layout.top_rail.y,
        16,
        layout.top_rail.height,
    );
    let spec = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            active_tab: Some(active),
            hovered_tab: Some(hover),
            ..ShellChromeHints::default()
        },
    );

    let rail = surface(&spec, CHROME_TOP_KEY);
    let active_pill = surface(&spec, CHROME_ACTIVE_TAB_KEY);
    let hover_pill = surface(&spec, CHROME_HOVER_TAB_KEY);
    let light_box = Rect::new(
        spec.viewport.x,
        spec.viewport.y,
        spec.viewport.width,
        layout.main.y.saturating_sub(spec.viewport.y),
    );
    assert_eq!(
        rail.clip,
        Some(light_box),
        "the rail card fades into the desk and the quiet gutter, never the transcript"
    );
    for pill in [active_pill, hover_pill] {
        assert_eq!(
            pill.clip,
            Some(light_box),
            "pill glow/shadow shares the rail's light box"
        );
        let canvas = pill.canvas_rect(spec.viewport);
        assert!(canvas.y >= spec.viewport.y);
        assert!(
            canvas.bottom() <= layout.main.y,
            "pill light never reaches the main card: {canvas:?} vs main {:?}",
            layout.main
        );
        assert!(canvas.x >= spec.viewport.x);
        assert!(canvas.right() <= spec.viewport.right());
    }
    assert!(
        active_pill.glow.is_none() && hover_pill.glow.is_none(),
        "neither pill emits light"
    );
    assert!(hover_pill.rim.is_some());
    let hover_step = Rgba::from_color(theme::CURSOR_LINE).unwrap();
    assert_eq!(
        hover_pill.fill, hover_step,
        "hover is the next neutral ladder step, not an accent tint"
    );
    assert_ne!(
        hover_pill.fill, rail.fill,
        "hover is visibly above the idle rail surface"
    );
    assert!(
        channel_sum(hover_pill.fill) > channel_sum(rail.fill),
        "hover is one surface step above the rail"
    );
    assert!(
        channel_sum(active_pill.fill) > channel_sum(hover_pill.fill),
        "the active pill is the strongest fill"
    );

    let no_hover = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            active_tab: Some(active),
            ..ShellChromeHints::default()
        },
    );
    assert!(!keys(&no_hover).contains(&CHROME_HOVER_TAB_KEY));
}

#[test]
fn hover_plans_a_lifted_pill_even_though_the_cells_are_unchanged() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let hover = Rect::new(
        layout.top_rail.x + 22,
        layout.top_rail.y,
        16,
        layout.top_rail.height,
    );
    let spec = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            active_tab: Some(Rect::new(
                layout.top_rail.x + 2,
                layout.top_rail.y,
                16,
                layout.top_rail.height,
            )),
            hovered_tab: Some(hover),
            ..ShellChromeHints::default()
        },
    );
    let pill = surface(&spec, CHROME_HOVER_TAB_KEY);
    assert_eq!(
        pill.fill,
        Rgba::from_color(theme::CURSOR_LINE).unwrap(),
        "the hovered pill carries the next ladder fill in the plan"
    );
    assert_ne!(pill.fill, surface(&spec, CHROME_TOP_KEY).fill);
    assert!(
        !render_chrome_png(pill, DEFAULT_CELL_SIZE).is_empty(),
        "the hovered surface renders its own pixels"
    );
}

#[test]
fn busy_composer_rim_is_stronger_than_idle_focus() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let idle = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            composer_focused: true,
            ..ShellChromeHints::default()
        },
    );
    let busy = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            composer_focused: true,
            composer_busy: true,
            ..ShellChromeHints::default()
        },
    );
    let idle = surface(&idle, CHROME_COMPOSER_KEY);
    let busy = surface(&busy, CHROME_COMPOSER_KEY);
    assert!(idle.glow.is_none() && busy.glow.is_none());
    assert!(busy.rim.unwrap().a > idle.rim.unwrap().a);
}

#[test]
fn glow_paints_a_halo_outside_the_card_body() {
    let mut surface = spec(10, 4).surfaces.pop().unwrap();
    surface.shadow = None;
    surface.ambient_shadow = None;
    surface.glow = Some(Glow {
        color: Rgba::new(46, 230, 246, 220),
        blur: 8,
    });
    let cell = CellSize {
        width: 8,
        height: 16,
    };
    let png = render_chrome_png(&surface, cell);
    let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
    let canvas_x = surface.rect.x.saturating_sub(surface.bleed_x);
    let body_left =
        u32::from(surface.rect.x - canvas_x) * u32::from(cell.width) + u32::from(surface.inset_px);
    let body_right = body_left + u32::from(surface.rect.width) * u32::from(cell.width)
        - u32::from(surface.inset_px) * 2;
    let x = (body_right + 3).min(decoded.width() - 1);
    let y = decoded.height() / 2;
    let pixel = decoded.get_pixel(x, y);
    assert!(pixel[3] > 0, "glow reaches the bleed outside the card");
    assert!(pixel[2] > pixel[0], "the halo keeps the accent hue");
}

#[test]
fn glow_fades_instead_of_clipping_at_the_canvas_edge() {
    // A blur wider than the reserved bleed used to paint a flat, boxy
    // halo right up to the canvas edge (visible in the gutter beside the
    // trust rail on the landing page).
    let mut surface = spec(10, 4).surfaces.pop().unwrap();
    surface.shadow = None;
    surface.ambient_shadow = None;
    surface.glow = Some(Glow {
        color: Rgba::new(46, 230, 246, 220),
        blur: 64,
    });
    let cell = CellSize {
        width: 8,
        height: 16,
    };
    let png = render_chrome_png(&surface, cell);
    let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
    let canvas_x = surface.rect.x.saturating_sub(surface.bleed_x);
    let body_left =
        u32::from(surface.rect.x - canvas_x) * u32::from(cell.width) + u32::from(surface.inset_px);
    let body_right = body_left + u32::from(surface.rect.width) * u32::from(cell.width)
        - u32::from(surface.inset_px) * 2;
    let y = decoded.height() / 2;
    let near_card = decoded.get_pixel(body_right + 1, y)[3];
    let at_canvas_edge = decoded.get_pixel(decoded.width() - 1, y)[3];
    assert!(near_card > 0, "the halo still starts at the card edge");
    assert!(
        at_canvas_edge < near_card / 4,
        "the halo fades out by the canvas edge instead of being cut off: \
             {at_canvas_edge} vs {near_card}"
    );
}

#[test]
fn main_card_never_emits_a_glow() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    for hints in [
        ShellChromeHints::default(),
        ShellChromeHints {
            composer_focused: true,
            composer_busy: true,
            ..ShellChromeHints::default()
        },
    ] {
        let spec = plan_shell_chrome_with(&layout, palette, hints);
        let main = surface(&spec, CHROME_MAIN_KEY);
        assert!(main.glow.is_none(), "the main card stays plain");
        assert_eq!(main.rim, Some(palette.rim));
    }
}

#[test]
fn moving_the_active_tab_pill_does_not_invalidate_base_geometry() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let left = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            active_tab: Some(Rect::new(2, layout.top_rail.y, 10, 2)),
            hovered_tab: None,
            ..ShellChromeHints::default()
        },
    );
    let right = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            active_tab: Some(Rect::new(20, layout.top_rail.y, 14, 2)),
            hovered_tab: Some(Rect::new(40, layout.top_rail.y, 12, 2)),
            ..ShellChromeHints::default()
        },
    );
    assert!(
        same_base_geometry(&left, &right),
        "a tab switch or hover only moves the pill, it is not a resize"
    );
    let resized = desk_layout(119, 40);
    let resized = plan_shell_chrome_with(
        &resized,
        palette,
        ShellChromeHints {
            active_tab: Some(Rect::new(20, layout.top_rail.y, 14, 1)),
            ..ShellChromeHints::default()
        },
    );
    assert!(
        !same_base_geometry(&left, &resized),
        "a real resize still debounces and rebuilds"
    );
}

#[test]
fn adjacent_cards_keep_their_bleed_out_of_each_other() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let tab = Rect::new(3, layout.top_rail.y, 12, 1);
    // Cover the composer before and after the first prompt: it turns busy.
    for hints in [
        ShellChromeHints {
            active_tab: Some(tab),
            composer_focused: true,
            ..ShellChromeHints::default()
        },
        ShellChromeHints {
            active_tab: Some(tab),
            hovered_tab: None,
            composer_focused: true,
            composer_busy: true,
            ..ShellChromeHints::default()
        },
    ] {
        let spec = plan_shell_chrome_with(&layout, palette, hints);
        let main = surface(&spec, CHROME_MAIN_KEY);
        let composer = surface(&spec, CHROME_COMPOSER_KEY);
        let rail = surface(&spec, CHROME_TOP_KEY);
        let main_canvas = main.canvas_rect(spec.viewport);
        let composer_canvas = composer.canvas_rect(spec.viewport);
        let rail_canvas = rail.canvas_rect(spec.viewport);

        assert!(
            main_canvas.bottom() <= composer.rect.y,
            "main shadow/glow must stop above the composer: {:?} vs {:?}",
            main_canvas,
            composer.rect
        );
        assert!(
            main_canvas.bottom() > main.rect.bottom(),
            "the main card's shadow fades into the gutter beneath it"
        );
        assert!(
            composer_canvas.y >= main.rect.bottom(),
            "composer glow must stop below the main card: {:?} vs {:?}",
            composer_canvas,
            main.rect
        );
        assert_eq!(
            composer_canvas.y,
            main.rect.bottom(),
            "the composer shadow fades up into the gutter but not into the transcript"
        );
        assert!(
            main_canvas.y >= spec.viewport.y,
            "main bleed stays inside the viewport: {:?} vs {:?}",
            main_canvas,
            spec.viewport
        );
        assert!(
            rail_canvas.height > 0 && main_canvas.height > 0,
            "clipping never collapses a card"
        );
        assert!(
                rail_canvas.bottom() <= main.rect.y,
                "rail shadow/glow fades into the gutter but stops at the transcript's top edge: {:?} vs {:?}",
                rail_canvas,
                main.rect
            );
        assert!(
            rail_canvas.bottom() > rail.rect.bottom(),
            "the rail's one-row bar still casts light into the quiet gutter"
        );
    }
}

#[test]
fn main_and_trust_cards_share_a_bottom_edge_above_the_gutter() {
    let layout = desk_layout(120, 40);
    assert_eq!(
        layout.main.bottom(),
        layout.trust.bottom(),
        "the main window and trust rail share a bottom edge"
    );
    assert_eq!(
        layout.main.height, layout.trust.height,
        "both cards share the same height"
    );
    assert!(
        layout.composer_input.y > layout.main.bottom(),
        "a gutter separates the cards from the composer"
    );
    assert_eq!(
        layout.trust.x,
        layout.main.right() + 2,
        "a two-column gutter separates the main card from the rail"
    );
    let spec = plan_shell_chrome_with(
        &layout,
        ChromePalette::brand(),
        ShellChromeHints {
            composer_focused: true,
            composer_busy: true,
            ..ShellChromeHints::default()
        },
    );
    let main = surface(&spec, CHROME_MAIN_KEY);
    let canvas = main.canvas_rect(spec.viewport);
    assert_eq!(
        canvas.bottom(),
        layout.queue_chip.y,
        "the main shadow fills the gutter but does not leak into the composer"
    );
}

#[test]
fn main_shadow_fills_the_gutter_below_the_card_after_the_first_prompt() {
    let layout = desk_layout(120, 40);
    let spec = plan_shell_chrome_with(
        &layout,
        ChromePalette::brand(),
        ShellChromeHints {
            composer_focused: true,
            composer_busy: true,
            ..ShellChromeHints::default()
        },
    );
    let main = surface(&spec, CHROME_MAIN_KEY);
    let canvas = main.canvas_rect(spec.viewport);
    assert!(
        canvas.bottom() > main.rect.bottom(),
        "the gutter beneath the main card stays in its canvas"
    );
    let cell = CellSize {
        width: 8,
        height: 16,
    };
    let png = render_chrome_png_in(main, canvas, cell);
    let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
    let x = decoded.width() / 2;
    let y = decoded.height() - 1;
    assert!(
        decoded.get_pixel(x, y)[3] > 0,
        "the main shadow is still painted after the first prompt"
    );
}

#[test]
fn card_shadows_render_into_the_bleed_outside_the_body() {
    let layout = desk_layout(120, 40);
    let spec = plan_shell_chrome(&layout, ChromePalette::brand());
    let cell = CellSize {
        width: 8,
        height: 16,
    };
    for key in [CHROME_TOP_KEY, CHROME_MAIN_KEY, CHROME_TRUST_KEY] {
        let card = surface(&spec, key);
        let canvas = card.canvas_rect(spec.viewport);
        let png = render_chrome_png_in(card, canvas, cell);
        let decoded = image::load_from_memory(&png).unwrap().to_rgba8();

        let body_left =
            u32::from(card.rect.x - canvas.x) * u32::from(cell.width) + u32::from(card.inset_px);
        let body_top =
            u32::from(card.rect.y - canvas.y) * u32::from(cell.height) + u32::from(card.inset_px);
        let body_right = body_left + u32::from(card.rect.width) * u32::from(cell.width)
            - u32::from(card.inset_px) * 2;
        let body_bottom = body_top + u32::from(card.rect.height) * u32::from(cell.height)
            - u32::from(card.inset_px) * 2;

        let mid_x = decoded.width() / 2;
        let mid_y = decoded.height() / 2;
        assert!(
            decoded.get_pixel(body_left.saturating_sub(1), mid_y)[3] > 0,
            "{key} casts a left shadow"
        );
        assert!(
            decoded.get_pixel((body_right + 1).min(decoded.width() - 1), mid_y)[3] > 0,
            "{key} casts a right shadow"
        );
        if card.rect.y > spec.viewport.y {
            assert!(
                body_top > 4 && decoded.get_pixel(mid_x, body_top - 4)[3] > 0,
                "{key} casts a top shadow"
            );
        } else {
            assert_eq!(
                canvas.y, card.rect.y,
                "{key} sits on the top edge, so it has no top bleed"
            );
        }
        if card.rect.bottom() < spec.viewport.bottom() {
            assert!(
                decoded.get_pixel(mid_x, (body_bottom + 1).min(decoded.height() - 1))[3] > 0,
                "{key} casts a bottom shadow"
            );
        } else {
            assert_eq!(
                canvas.bottom(),
                card.rect.bottom(),
                "{key} sits on the bottom edge, so it has no bottom bleed"
            );
        }
    }
}

#[test]
fn rail_micro_cards_sit_above_the_trust_card_below_text_and_clip_to_it() {
    let layout = desk_layout(120, 40);
    let palette = ChromePalette::brand();
    let accent = |color: ratatui::style::Color| Rgba::from_color(color).unwrap();
    let cards: Vec<RailCard> = [
        ("rail:posture", theme::HEALTHY, 4),
        ("rail:telemetry", theme::ACCENT, 6),
        ("rail:provenance", theme::ACCENT_DIM, 8),
        ("rail:skills", theme::CONTEXT, 3),
    ]
    .into_iter()
    .scan(layout.trust.y + 1, |y, (key, color, height)| {
        let rect = Rect::new(layout.trust.x + 1, *y, layout.trust.width - 2, height);
        *y += height + 1;
        Some(RailCard {
            key,
            rect,
            accent: accent(color),
        })
    })
    .collect();

    let spec = plan_shell_chrome_with(
        &layout,
        palette,
        ShellChromeHints {
            rail_cards: cards.clone(),
            ..ShellChromeHints::default()
        },
    );
    let trust = surface(&spec, CHROME_TRUST_KEY);
    for card in &cards {
        let micro = surface(&spec, card.key);
        assert_eq!(micro.rect, card.rect, "the surface matches the drawn block");
        assert_eq!(micro.z, -4);
        assert!(micro.z > trust.z, "micro-cards sit above the trust card");
        assert!(micro.z < 0, "micro-cards stay behind text");
        assert_eq!(
            micro.fill, palette.elevated,
            "micro-card fill is one step above the trust card"
        );
        assert_eq!(micro.gradient, Some(palette.fill));
        assert_eq!(micro.inset_px, 1);
        assert_eq!((micro.bleed_x, micro.bleed_y), (1, 1));
        assert!(micro.shadow.is_some(), "micro-cards cast a small shadow");
        assert_eq!(micro.clip, Some(layout.trust), "viewports clip to the rail");
        assert_eq!(
            (micro.border.r, micro.border.g, micro.border.b),
            (card.accent.r, card.accent.g, card.accent.b),
            "the hairline carries the semantic accent"
        );
        assert!(
            micro.border.a < card.accent.a,
            "the accent border is drawn at low alpha"
        );
        let canvas = micro.canvas_rect(spec.viewport);
        assert!(canvas.x >= layout.trust.x && canvas.y >= layout.trust.y);
        assert!(canvas.right() <= layout.trust.right());
        assert!(canvas.bottom() <= layout.trust.bottom());
        assert!(canvas.width > 0 && canvas.height > 0);
    }
}

#[test]
fn narrow_layouts_plan_no_trust_card_but_keep_the_shell() {
    let layout = desk_layout(60, 40);
    assert_eq!(layout.trust.width, 0);
    let spec = plan_shell_chrome(&layout, ChromePalette::brand());
    assert!(!keys(&spec).contains(&CHROME_TRUST_KEY));
    assert!(keys(&spec).contains(&CHROME_BACKDROP_KEY));
    assert!(keys(&spec).contains(&CHROME_MAIN_KEY));
}

#[test]
fn overlay_plan_dims_the_frame_and_elevates_the_card() {
    let frame = Rect::new(0, 0, 120, 40);
    let card = Rect::new(20, 8, 80, 24);
    let spec = plan_overlay_chrome(frame, card, ChromePalette::brand());
    assert_eq!(
        keys(&spec),
        vec![CHROME_OVERLAY_DIM_KEY, CHROME_OVERLAY_CARD_KEY]
    );
    assert_eq!(surface(&spec, CHROME_OVERLAY_DIM_KEY).rect, frame);
    assert_eq!(surface(&spec, CHROME_OVERLAY_CARD_KEY).rect, card);
    assert!(surface(&spec, CHROME_OVERLAY_DIM_KEY).z < surface(&spec, CHROME_OVERLAY_CARD_KEY).z);
    assert!(surface(&spec, CHROME_OVERLAY_CARD_KEY).shadow.is_some());
}

#[test]
fn chrome_png_matches_the_cell_rectangle_and_is_transparent_at_the_corners() {
    let surface = spec(10, 4).surfaces.pop().unwrap();
    let cell = CellSize {
        width: 8,
        height: 16,
    };
    let png = render_chrome_png(&surface, cell);
    assert!(!png.is_empty());
    assert_eq!(&png[..8], b"\x89PNG\r\n\x1a\n");

    let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
    assert_eq!(decoded.width(), (10 + 2 * 2) * 8);
    assert_eq!(decoded.height(), (4 + 2) * 16);
    assert_eq!(decoded.get_pixel(0, 0)[3], 0, "corner is transparent");
    assert_eq!(
        decoded.get_pixel(decoded.width() / 2, decoded.height() / 2)[3],
        255,
        "card body is opaque"
    );
}

#[test]
fn card_borders_render_a_static_vertical_gradient() {
    let layout = LayoutAreas {
        main: Rect::new(0, 0, 80, 20),
        ..LayoutAreas::default()
    };
    let spec = plan_shell_chrome(&layout, ChromePalette::brand());
    let main = surface(&spec, CHROME_MAIN_KEY);
    let cell = CellSize {
        width: 8,
        height: 16,
    };
    let png = render_chrome_png(main, cell);
    let decoded = image::load_from_memory(&png).unwrap().to_rgba8();
    let x = decoded.width() / 2;
    let top_pad = u32::from(main.bleed_y) * u32::from(cell.height);
    let bottom_pad = top_pad;
    let inset = u32::from(main.inset_px);
    let top = decoded.get_pixel(x, top_pad + inset);
    let bottom = decoded.get_pixel(x, decoded.height() - bottom_pad - inset - 1);
    assert!(top[3] > 0 && bottom[3] > 0, "border is rendered");
    let luminance =
        |pixel: &image::Rgba<u8>| u32::from(pixel[0]) + u32::from(pixel[1]) + u32::from(pixel[2]);
    assert!(
        luminance(top) > luminance(bottom),
        "the border fades from a bright top to a deep bottom: {top:?} vs {bottom:?}"
    );
}

#[test]
fn chrome_effects_flow_through_recording_sink() {
    let caps = graphical_caps();
    let mut effects = crate::tui::effects::Effects::new(
        Box::new(RecordingSink::default()),
        caps,
        active_mode(),
        false,
    );
    let mut controller = ChromeController::default();
    controller.update(Some(spec(20, 10)), active_mode());
    controller.update(Some(spec(20, 10)), active_mode());
    for effect in controller.take_effects() {
        effects.emit(effect);
    }
    let recorded = effects.recording_effects().unwrap();
    assert!(
        recorded.iter().any(
            |effect| matches!(effect, Effect::Graphics(g) if graphics_text(g).contains("a=t,f=100"))
        ),
        "{recorded:?}"
    );
    assert!(
        recorded.iter().any(
            |effect| matches!(effect, Effect::Graphics(g) if graphics_text(g).contains("a=p"))
        ),
        "{recorded:?}"
    );
}
