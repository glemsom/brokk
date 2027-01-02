use super::super::tab_session::{record_skill, source_marker};
use super::*;
use crate::ctl::{ControlPlaneCaller, ControlPlanePosture, Method, PeerOrigin};
use ratatui::backend::TestBackend;
use ratatui::buffer::Buffer;
use ratatui::Terminal;
use std::time::Duration;

fn info(posture: &str) -> TrustInfo {
    TrustInfo {
        agent_name: "main".to_string(),
        posture: posture.to_string(),
        ssh_forwarding: false,
        keyring_forwarding: false,
        network_shared: true,
        ssh_key_warning: None,
        git_hook_warning: None,
        git_branch: "main".to_string(),
        instructions: Vec::new(),
        mcp_servers: Vec::new(),
        writable_paths: vec![PathBuf::from("/work"), PathBuf::from("/tmp/brokk/018f0a2c")],
        control_plane: ControlPlanePosture::default(),
        telemetry: TabTelemetry {
            model: "gpt-5".to_string(),
            context_window: 200_000,
            context_used: 0,
            tokens_in: 0,
            tokens_out: 0,
            last_turn_input_tokens: None,
            last_turn_output_tokens: None,
            cached_tokens: None,
            turns_used: 0,
            turn_cap: 250,
            usage_reported: false,
            elapsed: None,
            model_cost: 0.0,
            session_id: "018f0a2c-1234-7abc-9def-0123456789ab".to_string(),
            session_dir: PathBuf::from("/tmp/brokk/018f0a2c"),
            skills: Vec::new(),
        },
    }
}

fn populated() -> TrustInfo {
    let mut info = info("bubblewrap");
    info.git_branch = "feat/trust-panel".to_string();
    info.telemetry.session_id = "0192c1c4-407a-7d91-a3e8-7c10f29bd401".to_string();
    info.telemetry.session_dir = PathBuf::from(
        "/home/user/.local/state/brokk/sessions/0192c1c4-407a-7d91-a3e8-7c10f29bd401",
    );
    info.writable_paths = vec![
        PathBuf::from("/home/user/project"),
        info.telemetry.session_dir.clone(),
        PathBuf::from("/var/cache/project"),
    ];
    info.telemetry.context_used = 55_100;
    info.telemetry.tokens_in = 48_200;
    info.telemetry.tokens_out = 8_200;
    info.telemetry.last_turn_input_tokens = Some(1_200);
    info.telemetry.last_turn_output_tokens = Some(240);
    info.telemetry.cached_tokens = Some(40_600);
    info.telemetry.turns_used = 14;
    info.telemetry.turn_cap = 50;
    info.instructions = vec![("AGENTS.md".to_string(), InstructionSource::Workspace, false)];
    info.telemetry.skills = vec![("deploy".to_string(), 'W'), ("review".to_string(), 'U')];
    info.telemetry.usage_reported = true;
    info.telemetry.elapsed = Some(Duration::from_secs(10));
    info
}

fn buffer_text(buffer: &Buffer) -> String {
    let area = buffer.area;
    let mut out = String::new();
    for y in 0..area.height {
        for x in 0..area.width {
            out.push_str(buffer[(x, y)].symbol());
        }
        out.push('\n');
    }
    out
}

/// The foreground of the tag painted after `needle` on the first row naming
/// `row_needle`.
///
/// The rail conveys trust by color rather than by the tag's word, so a test
/// reads the tag's hue instead of matching the tag's text. `needle` is a byte
/// offset into the drawn line; `draw` pads every line to the rail's width, so
/// that offset is also a buffer column and the line's index is also the
/// buffer's row.
fn tag_fg_at(text: &str, buffer: &Buffer, row_needle: &str, needle: &str) -> Color {
    let row = row_of(text, row_needle).expect("row is drawn");
    let column = text
        .lines()
        .nth(row as usize)
        .expect("row is drawn")
        .find(needle)
        .expect("row names what the test looked up");
    // Scan forward for the tag's bracket rather than indexing it directly: the
    // rail's own border shares the row and the card's content does not start
    // at a fixed column.
    (column as u16..buffer.area.width)
        .find(|x| buffer[(*x, row)].symbol() == "[")
        .map(|x| buffer[(x + 1, row)].fg)
        .unwrap_or(Color::Reset)
}

fn row_of(text: &str, needle: &str) -> Option<u16> {
    text.lines()
        .position(|line| line.contains(needle))
        .map(|index| index as u16)
}

fn draw(info: &TrustInfo, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = super::super::layout(frame.area(), 2).trust;
            let rail = plan(area, info);
            render(frame, &rail, info, None, false);
        })
        .unwrap();
    buffer_text(terminal.backend().buffer())
}

fn draw_buffer(info: &TrustInfo, width: u16, height: u16) -> Buffer {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = super::super::layout(frame.area(), 2).trust;
            let rail = plan(area, info);
            render(frame, &rail, info, None, false);
        })
        .unwrap();
    terminal.backend().buffer().clone()
}

#[test]
fn gauge_fill_brightens_toward_its_leading_edge() {
    let spans = bar_spans(1.0, 8, theme::CONTEXT);
    assert_eq!(spans.len(), 8, "one span per filled cell");
    let colors: Vec<Color> = spans.iter().filter_map(|span| span.style.fg).collect();
    assert_eq!(colors.len(), 8);
    assert_eq!(colors.first(), Some(&theme::CONTEXT));
    assert_ne!(colors.first(), colors.last());
    // Each cell is brighter than the one before it.
    let luminance = |color: Color| match color {
        Color::Rgb(r, g, b) => u32::from(r) + u32::from(g) + u32::from(b),
        _ => 0,
    };
    assert!(
        colors
            .windows(2)
            .all(|pair| luminance(pair[0]) <= luminance(pair[1])),
        "fill is a monotonic ramp: {colors:?}"
    );
    let empty = bar_spans(0.0, 6, theme::CONTEXT);
    assert_eq!(empty.len(), 1);
    assert_eq!(empty[0].content.as_ref(), "▱▱▱▱▱▱");
}

#[test]
fn cost_chip_appears_only_with_known_pricing() {
    let mut info = info("bubblewrap");
    assert!(cost_chip(&info).is_none());

    info.telemetry.model_cost = 0.42;
    let chip = cost_chip(&info).expect("chip with a known cost");
    let text: String = chip.iter().map(|span| span.content.as_ref()).collect();
    assert_eq!(text, "cost $0.42");

    // The chip rides the existing token/cache rows only.
    let groups = session_token_groups(&info);
    assert!(groups.iter().any(|group| {
        group
            .iter()
            .map(|span| span.content.as_ref())
            .collect::<String>()
            == "cost $0.42"
    }));
}

#[test]
fn posture_wording_never_claims_network_filtering() {
    for posture in ["bubblewrap", "unsafe"] {
        let info = info(posture);
        let text = info.posture_description().to_lowercase();
        assert!(text.contains("shared / unfiltered"));
        assert!(!text.contains("network: filtered"));
        assert!(info
            .network_line()
            .to_lowercase()
            .contains("shared / unfiltered"));
    }
}

#[test]
fn posture_wording_follows_the_network_setting_off() {
    for posture in ["bubblewrap", "unsafe"] {
        let mut info = info(posture);
        info.network_shared = false;
        // The rail must not keep assuring unfiltered egress once the sandbox
        // has no route; a false assurance is worse than a silent gap.
        assert!(info.network_line().contains("off"));
        assert!(!info.network_line().contains("unfiltered"));
        assert!(!info.posture_description().contains("shared / unfiltered"));
    }
}

#[test]
fn posture_labels_mark_the_sandbox_state() {
    assert_eq!(info("bubblewrap").posture_line(), "🛡 BUBBLEWRAP (isolated)");
    assert!(info("unsafe").posture_line().contains("UNSAFE"));
    assert!(info("bubblewrap").is_sandboxed());
    assert!(!info("unsafe").is_sandboxed());
}

#[test]
fn posture_line_names_ssh_agent_only_when_forwarding_is_active() {
    let mut forwarded = populated();
    forwarded.ssh_forwarding = true;
    assert_eq!(populated().posture_line(), "🛡 BUBBLEWRAP (isolated)");
    assert_eq!(forwarded.posture_line(), "🛡 BUBBLEWRAP + SSH AGENT");
    // The unsafe posture never claims forwarding.
    let mut unsafe_posture = info("unsafe");
    unsafe_posture.ssh_forwarding = false;
    assert!(unsafe_posture.posture_line().contains("UNSAFE"));
}

#[test]
fn posture_line_names_keyring_forwarding_accurately_and_unsafe_never_claims_it() {
    let base = "Filesystem: workspace + /tmp scratch writable. Network: shared / unfiltered.";
    let mut ssh_only = populated();
    ssh_only.ssh_forwarding = true;
    assert_eq!(ssh_only.posture_description(), base);
    assert!(!ssh_only.posture_description().contains("Secret Service"));

    let mut keyring = populated();
    keyring.keyring_forwarding = true;
    assert_eq!(keyring.posture_line(), "🛡 BUBBLEWRAP + KEYRING");
    assert!(
        keyring.posture_line().contains("KEYRING") && !keyring.posture_line().contains("SSH"),
        "keyring-only posture must not claim SSH: {}",
        keyring.posture_line()
    );
    assert!(
        keyring.posture_description().contains("Secret Service"),
        "description should name the proxied Secret Service: {}",
        keyring.posture_description()
    );
    assert!(
        !keyring.posture_description().contains("SSH"),
        "keyring-only description must not mention SSH: {}",
        keyring.posture_description()
    );

    let mut both = populated();
    both.ssh_forwarding = true;
    both.keyring_forwarding = true;
    assert_eq!(both.posture_line(), "🛡 BUBBLEWRAP + SSH/KEYRING");
    assert!(both.posture_description().contains("Secret Service"));

    let mut unsafe_posture = info("unsafe");
    unsafe_posture.ssh_forwarding = true;
    unsafe_posture.keyring_forwarding = true;
    assert!(unsafe_posture.posture_line().contains("UNSAFE"));
    assert!(!unsafe_posture.posture_line().contains("KEYRING"));
    assert!(!unsafe_posture.posture_line().contains("SSH"));
    assert!(!unsafe_posture
        .posture_description()
        .contains("Secret Service"));
}

fn with_ssh_warning() -> TrustInfo {
    let mut info = populated();
    info.ssh_key_warning = Some(crate::sandbox::SshKeyHidingWarning::WritablePath(
        PathBuf::from("/home/user/.ssh"),
    ));
    info
}

#[test]
fn rail_snapshot_ssh_key_hiding_bypass_warning() {
    let text = draw(&with_ssh_warning(), 80, 70);
    let flat = text
        .replace('│', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(flat.contains("SSH key hiding bypassed"), "{text}");
    assert!(flat.contains("~/.ssh"), "{text}");
    assert!(flat.contains("private keys are exposed"), "{text}");
    insta::assert_snapshot!("rail_ssh_key_hiding_bypass_warning", text);
}

fn with_git_hook_warning() -> TrustInfo {
    let mut info = populated();
    info.git_hook_warning = Some(crate::git_hooks::GitHookWarning::new(vec![
        "new executable hook /work/.git/hooks/pre-commit".to_string(),
    ]));
    info
}

#[test]
fn rail_snapshot_git_hook_change_warning() {
    let info = with_git_hook_warning();
    let text = draw(&info, 80, 70);
    let flat = text
        .replace('│', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(flat.contains("GIT HOOK WARNING"), "{text}");
    assert!(flat.contains("Git hook machinery changed"), "{text}");
    assert!(flat.contains(".git/hooks/pre-"), "{text}");
    assert!(
        flat.contains("review your hooks before running git"),
        "{text}"
    );
    let area = Rect::new(0, 0, 80, 70);
    let rail = plan(area, &info);
    assert!(rail
        .cards
        .iter()
        .any(|card| card.key == KEY_GIT_HOOK_WARNING));
    insta::assert_snapshot!("rail_git_hook_change_warning", text);
}

#[test]
fn descendant_writable_path_warning_names_the_path_on_the_rail() {
    let mut info = populated();
    let path = PathBuf::from("/home/user/.ssh/keys");
    info.ssh_key_warning = Some(crate::sandbox::SshKeyHidingWarning::WritablePath(
        path.clone(),
    ));
    let text = draw(&info, 80, 70);
    let flat = text
        .replace('│', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(flat.contains("SSH key hiding bypassed"), "{text}");
    assert!(flat.contains(&path.display().to_string()), "{text}");
    assert!(flat.contains("~/.ssh"), "{text}");
    assert!(flat.contains("private keys are exposed"), "{text}");
    assert!(plan(Rect::new(0, 0, 80, 70), &info)
        .cards
        .iter()
        .any(|card| card.key == KEY_SSH_WARNING));
}

#[test]
fn unusable_home_warning_mentions_home_and_keeps_the_rail_layout() {
    let mut info = populated();
    info.ssh_key_warning = Some(crate::sandbox::SshKeyHidingWarning::UnusableHome);
    let text = draw(&info, 80, 70);
    let flat = text
        .replace('│', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(flat.contains("SSH key hiding bypassed"), "{text}");
    assert!(flat.contains("HOME is unusable"), "{text}");
    for (width, height) in [(24u16, 24u16), (40, 30), (40, 50), (80, 70)] {
        let area = Rect::new(0, 0, width, height);
        let rail = plan(area, &info);
        let mut cursor = area.y + 1;
        if let Some(face) = rail.face {
            assert!(face.y >= cursor);
            cursor = face.bottom();
        }
        for card in &rail.cards {
            assert!(
                card.rect.y >= cursor,
                "{width}x{height}: {} overlaps the previous section",
                card.key
            );
            assert!(card.rect.bottom() <= area.bottom());
            cursor = card.rect.bottom();
        }
    }
}

#[test]
fn writable_summary_stays_compact() {
    let mut info = info("bubblewrap");
    assert_eq!(info.writable_summary(), "workspace + tmp");
    info.writable_paths.push(PathBuf::from("/extra/a"));
    info.writable_paths.push(PathBuf::from("/extra/b"));
    assert_eq!(info.writable_summary(), "workspace + tmp + 2x");
}

#[test]
fn placeholder_rows_are_dashes_never_zeroes() {
    let info = info("bubblewrap");
    assert!(!info.telemetry.has_usage());
    assert_eq!(info.telemetry.cache_line(), "—");
    assert_eq!(info.telemetry.tokens_in_line(), "—");
    assert_eq!(info.telemetry.tokens_out_line(), "—");
    assert_eq!(info.telemetry.context_usage_percent(), None);
    assert_eq!(info.telemetry.context_line(), "Context Window   — / 200.0k");
}

#[test]
fn cache_math_reports_percent() {
    let mut info = info("bubblewrap");
    info.telemetry.tokens_in = 48_200;
    info.telemetry.tokens_out = 8_200;
    info.telemetry.cached_tokens = Some(40_600);
    info.telemetry.usage_reported = true;

    assert_eq!(info.telemetry.cache_line(), "84.2%");
    assert!((info.telemetry.cache_hit_percent().unwrap() - 84.232).abs() < 0.01);
    assert!(info.telemetry.cache_fraction() > 0.84 && info.telemetry.cache_fraction() < 0.85);
}

#[test]
fn context_math_clamps_the_bar_but_keeps_the_real_percentage() {
    let mut info = info("bubblewrap");
    info.telemetry.usage_reported = true;
    info.telemetry.context_used = 25_000;
    assert_eq!(info.telemetry.context_percent(), 12.5);
    assert_eq!(info.telemetry.context_usage_percent(), Some(12.5));
    assert_eq!(info.telemetry.context_fraction(), 0.125);

    info.telemetry.context_used = 300_000;
    assert_eq!(info.telemetry.context_percent(), 150.0);
    assert_eq!(info.telemetry.context_fraction(), 1.0);
}

#[test]
fn rail_omits_last_turn_usage() {
    let mut info = populated();
    info.telemetry.last_turn_input_tokens = Some(1_200);
    info.telemetry.last_turn_output_tokens = Some(240);
    let text = draw(&info, 120, 40);
    assert!(
        !text.contains("last in"),
        "the flaky last-turn row stays off the rail: {text}"
    );
    assert!(
        !text.contains("tok/s"),
        "misleading speed is absent: {text}"
    );
}

#[test]
fn turns_progress_is_clamped() {
    let mut info = info("bubblewrap");
    info.telemetry.turns_used = 3;
    assert_eq!(info.telemetry.turns_line(), "Turns / Session Cap   3 / 250");
    assert!((info.telemetry.turns_fraction() - 0.012).abs() < 0.001);

    info.telemetry.turns_used = 500;
    assert_eq!(info.telemetry.turns_fraction(), 1.0);
}

#[test]
fn skill_sources_normalize_to_user_or_workspace_markers() {
    assert_eq!(source_marker("workspace"), 'W');
    assert_eq!(source_marker("user"), 'U');
    assert_eq!(source_marker("W"), 'W');
    assert_eq!(source_marker("U"), 'U');

    let mut info = info("bubblewrap");
    record_skill(&mut info.telemetry.skills, "deploy", "user");
    record_skill(&mut info.telemetry.skills, "review", "workspace");
    record_skill(&mut info.telemetry.skills, "deploy", "workspace");
    assert_eq!(
        info.telemetry.skills,
        vec![("deploy".to_string(), 'W'), ("review".to_string(), 'W')]
    );
}

#[test]
fn short_session_id_is_bounded_but_copy_uses_the_full_value() {
    let info = info("bubblewrap");
    assert_eq!(info.telemetry.short_session_id(), "018f0a2c");
    assert_eq!(
        info.copy_value(CopyField::SessionGuid),
        info.telemetry.session_id
    );
    assert_eq!(
        info.copy_value(CopyField::SessionTemp),
        info.telemetry.session_dir.display().to_string()
    );
}

#[test]
fn provenance_keeps_only_session_facts() {
    let info = populated();
    let text = draw(&info, 120, 40);
    assert!(text.contains("Session GUID"), "{text}");
    assert!(text.contains("Temp Path"), "{text}");
    assert!(
        !text.contains("feat/trust-panel") && !text.contains("project"),
        "the workspace and branch belong to the top bar, not the SESSION card: {text}"
    );
}

#[test]
fn reads_the_branch_from_a_git_head_file() {
    let dir = tempfile::tempdir().unwrap();
    let git = dir.path().join(".git");
    std::fs::create_dir(&git).unwrap();
    std::fs::write(git.join("HEAD"), "ref: refs/heads/feature/x\n").unwrap();
    assert_eq!(read_git_branch(dir.path()), "feature/x");
}

#[test]
fn missing_git_dir_is_not_an_error() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(read_git_branch(dir.path()), "—");
}

#[test]
fn copy_affordances_expose_the_full_values_and_clickable_rects() {
    let info = populated();
    let backend = TestBackend::new(180, 50);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut hitboxes = Vec::new();
    terminal
        .draw(|frame| {
            let area = super::super::layout(frame.area(), 2).trust;
            let rail = plan(area, &info);
            hitboxes = render(frame, &rail, &info, None, false);
        })
        .unwrap();

    assert_eq!(hitboxes.len(), 2);
    let guid = hitboxes
        .iter()
        .find(|hit| hit.field == CopyField::SessionGuid)
        .unwrap();
    let temp = hitboxes
        .iter()
        .find(|hit| hit.field == CopyField::SessionTemp)
        .unwrap();
    assert_eq!(guid.value, info.telemetry.session_id);
    assert_eq!(temp.value, info.telemetry.session_dir.display().to_string());
    assert_eq!(guid.rect.width, 6);
    assert_eq!(temp.rect.width, 6);
    assert!(guid.rect.y >= 2 && guid.rect.y < 50);
    assert!(temp.rect.y > guid.rect.y);
}

#[test]
fn face_renders_without_a_card_and_the_fallback_is_a_quiet_mark() {
    let text = draw(&info("bubblewrap"), 80, 24);
    assert!(!text.contains("FACE"), "no face card title: {text}");
    assert!(
        !text.contains("graphics unavailable"),
        "no extra fallback hint text: {text}"
    );
    assert!(text.contains("◈ BROKK ◈"), "fallback mark: {text}");
}

#[test]
fn face_height_grows_by_size_class_and_stays_tight() {
    assert_eq!(desired_face_height(15), 5);
    assert_eq!(desired_face_height(31), 7);
    assert_eq!(desired_face_height(41), 13);
}

#[test]
fn short_rails_shrink_the_face_before_starving_core_sections() {
    assert_eq!(face_height_for(11), 3);
    assert_eq!(face_height_for(13), 5);
    assert_eq!(face_height_for(15), 5);
    assert_eq!(face_height_for(41), 13);
}

#[test]
fn plan_reserves_the_face_rows_and_gives_none_when_too_small() {
    let area = Rect::new(80, 1, 40, 24);
    let rail = plan(area, &info("bubblewrap"));
    let face = rail.face.expect("rail reserves a face");
    assert_eq!(face.x, area.x + 1);
    assert_eq!(face.y, area.y + 1);
    assert_eq!(face.width, area.width - 2);
    assert_eq!(face.height, face_height_for(area.height - 2));
    assert!(face.bottom() < area.bottom());

    assert_eq!(plan(Rect::new(0, 0, 8, 4), &info("bubblewrap")).face, None);
    assert_eq!(plan(Rect::new(0, 0, 40, 3), &info("bubblewrap")).face, None);
}

#[test]
fn plan_drops_low_priority_sections_before_core_telemetry() {
    let area = Rect::new(0, 0, 40, 20);
    let rail = plan(area, &populated());
    let keys: Vec<&str> = rail.cards.iter().map(|card| card.key).collect();
    assert_eq!(keys, vec![KEY_POSTURE, KEY_TELEMETRY, KEY_INSTRUCTIONS]);
    assert!(rail.face.is_some());
    for card in &rail.cards {
        assert!(area.contains(card.rect.as_position()));
        assert!(card.rect.right() <= area.right());
        assert!(card.rect.bottom() <= area.bottom());
    }
}

#[test]
fn plan_keeps_full_provenance_inside_a_compact_rail() {
    let area = Rect::new(0, 0, 40, 34);
    let rail = plan(area, &populated());
    let provenance = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_PROVENANCE)
        .expect("mid rail keeps provenance");
    // The freed telemetry row lets the full wrapped layout fit here.
    assert_eq!(provenance.rect.height, 8);
    let layout = rail.provenance.as_ref().expect("planned provenance");
    assert!(!layout.compact);

    let tall = plan(Rect::new(0, 0, 40, 50), &populated());
    let tall_provenance = tall
        .cards
        .iter()
        .find(|card| card.key == KEY_PROVENANCE)
        .expect("tall rail keeps provenance");
    assert!(tall_provenance.rect.height >= provenance.rect.height);
    let tall_layout = tall.provenance.as_ref().expect("planned provenance");
    assert!(!tall_layout.compact);
}

#[test]
fn plan_selects_the_telemetry_layout_from_the_planned_card_geometry() {
    let wide = plan(Rect::new(0, 0, 60, 50), &populated());
    assert_eq!(wide.telemetry_layout, TelemetryLayout::Wide);

    let full = plan(Rect::new(0, 0, 39, 50), &populated());
    assert_eq!(full.telemetry_layout, TelemetryLayout::Full);

    // Inner card width is 36 (<38), so the wide rule misses even though
    // the card is six content rows tall; compact takes over.
    let compact = plan(Rect::new(0, 0, 40, 50), &populated());
    assert_eq!(compact.telemetry_layout, TelemetryLayout::Compact);

    let tiny = plan(Rect::new(0, 0, 80, 20), &populated());
    assert_eq!(tiny.telemetry_layout, TelemetryLayout::Tiny);
}

#[test]
fn plan_full_provenance_reconstructs_the_values_and_matches_card_height() {
    let info = populated();
    let rail = plan(Rect::new(0, 0, 40, 50), &info);
    let layout = rail.provenance.as_ref().expect("planned provenance");
    assert!(!layout.compact);
    assert_eq!(layout.guid_lines.concat(), info.telemetry.session_id);
    assert_eq!(
        layout.temp_lines.concat(),
        info.telemetry.session_dir.display().to_string()
    );
    let card = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_PROVENANCE)
        .expect("provenance card");
    assert_eq!(card.rect.height, layout.height());
}

#[test]
fn plan_compact_provenance_ellipsizes_to_one_line_each() {
    let info = populated();
    let rail = plan(Rect::new(0, 0, 20, 30), &info);
    let layout = rail.provenance.as_ref().expect("planned provenance");
    assert!(layout.compact);
    assert_eq!(layout.guid_lines.len(), 1);
    assert_eq!(layout.temp_lines.len(), 1);
    assert_eq!(layout.height(), 6);
    let card = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_PROVENANCE)
        .expect("provenance card");
    assert_eq!(card.rect.height, 6);
    assert_eq!(card.rect.height, layout.height());
}

#[test]
fn plan_sections_never_overlap_and_follow_reading_order() {
    for height in [20u16, 24, 30, 40, 50, 70] {
        let rail = plan(Rect::new(4, 1, 40, height), &populated());
        let mut cursor = rail.area.y + 1;
        if let Some(face) = rail.face {
            assert!(face.y >= cursor);
            cursor = face.bottom();
        }
        for card in &rail.cards {
            assert!(
                card.rect.y >= cursor,
                "height {height}: {} overlaps the previous section",
                card.key
            );
            cursor = card.rect.bottom();
        }
    }
}

#[test]
fn outer_border_has_no_title_and_no_live_indicator() {
    let text = draw(&populated(), 180, 50);
    assert!(!text.contains("TRUST"), "no rail title: {text}");
    assert!(!text.contains("LIVE"), "no live indicator: {text}");
    assert!(text.contains('╭'), "rounded outer border remains");
}

#[test]
fn telemetry_leads_with_the_active_model_at_every_rail_height() {
    for (width, height) in [(80u16, 24u16), (120, 40), (180, 50)] {
        let text = draw(&populated(), width, height);
        let lines: Vec<&str> = text.lines().collect();
        let title = lines
            .iter()
            .position(|line| line.contains("TELEMETRY"))
            .unwrap_or_else(|| panic!("telemetry card at {width}x{height}: {text}"));
        let first = lines
            .get(title + 1)
            .unwrap_or_else(|| panic!("telemetry content at {width}x{height}"));
        assert!(
            first.contains("gpt-5"),
            "model leads telemetry at {width}x{height}: {first:?}\n{text}"
        );
    }
}

#[test]
fn short_rails_keep_the_model_and_budget_visible() {
    let text = draw(&populated(), 120, 20);
    let lines: Vec<&str> = text.lines().collect();
    let title = lines
        .iter()
        .position(|line| line.contains("TELEMETRY"))
        .unwrap_or_else(|| panic!("telemetry card: {text}"));
    assert!(
        lines
            .get(title + 1)
            .is_some_and(|line| line.contains("gpt-5")),
        "model leads telemetry: {text}"
    );
    assert!(
        text.contains("cache 84%"),
        "cache chip stays visible: {text}"
    );
    assert!(text.contains("Ctx"), "context meter stays visible: {text}");
    assert!(text.contains("Turns"), "turn meter stays visible: {text}");
}

#[test]
fn compact_telemetry_keeps_large_token_values_unclipped() {
    let mut info = populated();
    info.telemetry.context_used = 199_800;
    info.telemetry.tokens_in = 250_000;
    info.telemetry.tokens_out = 50_000;
    let text = draw(&info, 80, 24);
    assert!(
        !text.contains("250.0") && !text.contains("total in"),
        "narrow rails drop the totals row instead of truncating values: {text}"
    );
}

#[test]
fn budget_helpers_expose_headroom_and_rates() {
    let mut sample = populated();
    sample.telemetry.context_used = 55_100;
    assert_eq!(
        sample.telemetry.context_left_line().as_deref(),
        Some("144.9k")
    );
    assert_eq!(sample.telemetry.turns_left(), 36);
    let empty = info("bubblewrap");
    assert_eq!(empty.telemetry.context_left_line(), None);
    assert_eq!(empty.telemetry.turns_left(), 250);
}

fn draw_pixel(info: &TrustInfo, width: u16, height: u16) -> String {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    terminal
        .draw(|frame| {
            let area = super::super::layout(frame.area(), 2).trust;
            let rail = plan(area, info);
            render(frame, &rail, info, None, true);
        })
        .unwrap();
    buffer_text(terminal.backend().buffer())
}

fn render_at(
    info: &TrustInfo,
    width: u16,
    height: u16,
    pixel_chrome: bool,
) -> (String, Vec<CopyHitbox>) {
    let backend = TestBackend::new(width, height);
    let mut terminal = Terminal::new(backend).unwrap();
    let mut result = None;
    terminal
        .draw(|frame| {
            let area = super::super::layout(frame.area(), 2).trust;
            let rail = plan(area, info);
            result = Some(render(frame, &rail, info, None, pixel_chrome));
        })
        .unwrap();
    (
        buffer_text(terminal.backend().buffer()),
        result.expect("trust render ran"),
    )
}

#[test]
fn plan_exposes_a_semantic_micro_card_per_section() {
    let area = Rect::new(0, 0, 40, 68);
    let rail = plan(area, &populated());
    let keys: Vec<&str> = rail.cards.iter().map(|card| card.key).collect();
    assert_eq!(
        keys,
        vec![
            KEY_POSTURE,
            KEY_TELEMETRY,
            KEY_PROVENANCE,
            KEY_INSTRUCTIONS,
            KEY_SKILLS
        ],
        "every section is a micro-card in reading order"
    );

    let accents: Vec<Rgba> = rail.cards.iter().map(|card| card.accent).collect();
    for pair in accents.windows(2) {
        assert_ne!(pair[0], pair[1], "each section carries its own accent");
    }
    assert_eq!(
        rail.cards[0].accent,
        Rgba::from_color(theme::HEALTHY).unwrap(),
        "sandbox posture is healthy green"
    );
    assert_eq!(
        rail.cards[2].accent,
        Rgba::from_color(theme::ACCENT_DIM).unwrap(),
        "sandboxed provenance is the quiet accent"
    );
    assert_eq!(
        rail.cards[3].accent,
        Rgba::from_color(theme::WARN).unwrap(),
        "instructions carry the warning hue: repo content steers the agent"
    );
    assert_eq!(
        rail.cards[4].accent,
        Rgba::from_color(theme::CONTEXT).unwrap(),
        "skills keep the context hue"
    );

    // Cards stay inside the rail and keep a printable height.
    for card in &rail.cards {
        assert!(card.rect.width > 0 && card.rect.height >= 3, "{card:?}");
    }
    assert!(
        rail.cards
            .windows(2)
            .all(|pair| pair[0].rect.y + pair[0].rect.height <= pair[1].rect.y),
        "micro-cards never overlap: {:?}",
        rail.cards
    );
    let (_, copies) = render_at(&populated(), 180, 70, true);
    assert_eq!(copies.len(), 2, "copy affordances survive");
}

#[test]
fn the_instructions_card_names_each_loaded_file_and_its_trust() {
    let mut info = populated();
    info.instructions = vec![
        ("AGENTS.md".to_string(), InstructionSource::User, false),
        ("CLAUDE.md".to_string(), InstructionSource::Workspace, true),
    ];

    let (text, _) = render_at(&info, 180, 70, false);
    let area = super::super::layout(Rect::new(0, 0, 180, 70), 2).trust;
    let rail = plan(area, &info);

    assert!(text.contains("INSTRUCTIONS"), "{text}");
    assert!(text.contains("AGENTS.md"), "{text}");
    assert!(text.contains("CLAUDE.md"), "{text}");
    assert!(
        text.contains("[U]") && text.contains("[W]"),
        "each file carries its single-letter rail tag: {text}"
    );
    assert!(text.contains("(capped)"), "a capped file says so: {text}");
    // Trust is carried by color, not by the tag's word: each file's tag is
    // painted in its own hue.
    let buffer = draw_buffer(&info, 180, 70);
    assert_eq!(
        tag_fg_at(&text, &buffer, "AGENTS.md", "AGENTS.md"),
        theme::HEALTHY,
        "the user file's tag is healthy green: {text}"
    );
    assert_eq!(
        tag_fg_at(&text, &buffer, "CLAUDE.md", "CLAUDE.md"),
        theme::WARN,
        "the workspace file's tag is warning amber: {text}"
    );
    assert!(
        rail.cards.iter().any(|card| card.key == KEY_INSTRUCTIONS),
        "the section is exposed to the shell"
    );
}

#[test]
fn the_instructions_card_sizes_to_the_files_it_names() {
    let area = Rect::new(0, 0, 40, 90);

    // One loaded file is one row, so the card asks for one content row plus
    // its chrome instead of the old fixed body.
    let one = plan(area, &populated());
    let card = one
        .cards
        .iter()
        .find(|card| card.key == KEY_INSTRUCTIONS)
        .expect("instructions card");
    assert_eq!(card.rect.height, 3, "a single AGENTS.md gets a tight card");

    // A second file earns the extra row; the card is still short of the tall
    // rail's old fixed height.
    let mut info = populated();
    info.instructions
        .push(("CLAUDE.md".to_string(), InstructionSource::Workspace, false));
    let two = plan(area, &info);
    let card = two
        .cards
        .iter()
        .find(|card| card.key == KEY_INSTRUCTIONS)
        .expect("instructions card");
    assert_eq!(card.rect.height, 4, "each loaded file adds one row");
}

#[test]
fn the_instructions_card_says_so_when_no_file_was_loaded() {
    let (text, _) = render_at(&info("bubblewrap"), 180, 70, false);

    assert!(
        text.contains("no AGENTS.md loaded"),
        "an empty set is explicit, not a blank card: {text}"
    );
}

#[test]
fn set_instructions_replaces_the_rail_rows_from_the_loader() {
    let mut info = info("bubblewrap");
    let set = InstructionSet::from_files(vec![crate::instructions::Instructions {
        path: PathBuf::from("/work/AGENTS.md"),
        source: InstructionSource::Workspace,
        body: "rules\n".to_string(),
    }]);

    info.set_instructions(&set);

    assert_eq!(info.instructions.len(), 1);
    assert_eq!(info.instructions[0].0, "AGENTS.md");
    assert_eq!(info.instructions[0].1, InstructionSource::Workspace);
}

#[test]
fn pixel_mode_drops_borders_and_keeps_values_in_place() {
    let (text, _) = render_at(&populated(), 180, 70, false);
    let (pixel, _) = render_at(&populated(), 180, 70, true);

    assert!(text.contains('╭'), "text mode keeps box-drawn cards");
    for glyph in ['╭', '╮', '╰', '╯', '│', '─'] {
        assert!(
            !pixel.contains(glyph),
            "pixel mode drops every box glyph {glyph:?}: {pixel}"
        );
    }
    assert!(pixel.contains('●'), "headers use an accent dot: {pixel}");
    assert!(
        pixel.contains("SANDBOX POSTURE")
            && pixel.contains("TELEMETRY")
            && pixel.contains("SESSION")
            && pixel.contains("SKILLS INVOKED"),
        "typographic headers replace the box titles: {pixel}"
    );

    // Values keep the same row and column: the bordered inner rectangle is
    // still the text area in both modes.
    let position = |text: &str, needle: &str| {
        text.lines().enumerate().find_map(|(row, line)| {
            line.find(needle)
                .map(|byte| (row, line[..byte].chars().count()))
        })
    };
    for needle in ["gpt-5", "deploy"] {
        assert_eq!(
            position(&text, needle),
            position(&pixel, needle),
            "{needle:?} must not move between text and pixel mode"
        );
    }
}

#[test]
fn pixel_mode_preserves_the_copy_hitboxes() {
    let (_, text) = render_at(&populated(), 180, 50, false);
    let (_, pixel) = render_at(&populated(), 180, 50, true);
    let copies = |copies: &[CopyHitbox]| {
        copies
            .iter()
            .map(|copy| (copy.field, copy.rect, copy.value.clone()))
            .collect::<Vec<_>>()
    };
    assert_eq!(copies(&pixel), copies(&text));
    assert_eq!(pixel.len(), 2);
}

#[test]
fn rail_pixel_snapshot_80x24_populated() {
    insta::assert_snapshot!(
        "rail_pixel_80x24_populated",
        draw_pixel(&populated(), 80, 24)
    );
}

#[test]
fn rail_pixel_snapshot_120x40_populated() {
    insta::assert_snapshot!(
        "rail_pixel_120x40_populated",
        draw_pixel(&populated(), 120, 40)
    );
}

#[test]
fn rail_pixel_snapshot_120x20_populated() {
    // Short rail: compact height class drops provenance and skills, so the
    // pixel snapshot proves the sections that remain still read as cards.
    insta::assert_snapshot!(
        "rail_pixel_120x20_populated",
        draw_pixel(&populated(), 120, 20)
    );
}

#[test]
fn rail_plan_uses_tab_telemetry_scenarios_without_rendering() {
    let area = Rect::new(0, 0, 60, 40);
    let zero = info("bubblewrap");
    assert!(!zero.telemetry.has_usage());
    assert_eq!(zero.telemetry.tokens_in_line(), "—");
    assert_eq!(zero.telemetry.cache_line(), "—");
    assert_eq!(zero.telemetry.context_percent_line(), "—");
    assert_eq!(zero.telemetry.elapsed_line(), "—");
    let rail = plan(area, &zero);
    let zero_accent = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_TELEMETRY)
        .expect("telemetry card")
        .accent;

    let mut info = info("bubblewrap");
    info.telemetry.usage_reported = true;
    info.telemetry.tokens_in = 1_000;
    info.telemetry.tokens_out = 200;
    info.telemetry.cached_tokens = Some(250);
    info.telemetry.context_used = 1_200;
    info.telemetry.turns_used = 4;
    info.telemetry.turn_cap = 50;
    info.telemetry.elapsed = Some(Duration::from_secs(2));
    assert_eq!(info.telemetry.cache_line(), "25.0%");
    assert_eq!(info.telemetry.context_percent_line(), "0.6%");
    assert_eq!(info.telemetry.elapsed_line(), "2.0s");
    let rail = plan(area, &info);
    let telemetry_card = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_TELEMETRY)
        .expect("telemetry card");
    assert_ne!(
        telemetry_card.accent, zero_accent,
        "active turn telemetry drives the rail accent"
    );

    // Compaction spend changes totals but not the task context gauge.
    info.telemetry.tokens_in = 1_600;
    info.telemetry.tokens_out = 240;
    info.telemetry.cached_tokens = Some(150);
    assert_eq!(info.telemetry.context_percent_line(), "0.6%");
    assert_eq!(info.telemetry.cache_line(), "9.4%");
    let rail = plan(area, &info);
    assert!(rail.cards.iter().any(|card| card.key == KEY_TELEMETRY));

    info.telemetry.context_used = 180_000;
    let rail = plan(area, &info);
    let telemetry_card = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_TELEMETRY)
        .expect("telemetry card");
    assert_ne!(
        telemetry_card.accent,
        Rgba::from_color(theme::CONTEXT).unwrap(),
        "near-limit context telemetry changes the rail accent"
    );
}

#[test]
fn rail_pixel_snapshot_180x50_populated() {
    insta::assert_snapshot!(
        "rail_pixel_180x50_populated",
        draw_pixel(&populated(), 180, 50)
    );
}

fn ssh_forwarding_populated() -> TrustInfo {
    let mut info = populated();
    info.ssh_forwarding = true;
    info
}

#[test]
fn rail_snapshot_80x24_populated_ssh_forwarding() {
    insta::assert_snapshot!(
        "rail_80x24_populated_ssh_forwarding",
        draw(&ssh_forwarding_populated(), 80, 24)
    );
}

#[test]
fn rail_snapshot_120x40_populated_ssh_forwarding() {
    insta::assert_snapshot!(
        "rail_120x40_populated_ssh_forwarding",
        draw(&ssh_forwarding_populated(), 120, 40)
    );
}

#[test]
fn rail_pixel_snapshot_80x24_populated_ssh_forwarding() {
    insta::assert_snapshot!(
        "rail_pixel_80x24_populated_ssh_forwarding",
        draw_pixel(&ssh_forwarding_populated(), 80, 24)
    );
}

#[test]
fn rail_pixel_snapshot_120x40_populated_ssh_forwarding() {
    insta::assert_snapshot!(
        "rail_pixel_120x40_populated_ssh_forwarding",
        draw_pixel(&ssh_forwarding_populated(), 120, 40)
    );
}

fn keyring_forwarding_populated() -> TrustInfo {
    let mut info = populated();
    info.keyring_forwarding = true;
    info
}

fn keyring_and_ssh_forwarding_populated() -> TrustInfo {
    let mut info = populated();
    info.ssh_forwarding = true;
    info.keyring_forwarding = true;
    info
}

#[test]
fn rail_snapshot_80x24_populated_keyring_forwarding() {
    insta::assert_snapshot!(
        "rail_80x24_populated_keyring_forwarding",
        draw(&keyring_forwarding_populated(), 80, 24)
    );
}

#[test]
fn rail_snapshot_120x40_populated_keyring_forwarding() {
    insta::assert_snapshot!(
        "rail_120x40_populated_keyring_forwarding",
        draw(&keyring_forwarding_populated(), 120, 40)
    );
}

#[test]
fn rail_snapshot_80x24_populated_keyring_and_ssh_forwarding() {
    insta::assert_snapshot!(
        "rail_80x24_populated_keyring_and_ssh_forwarding",
        draw(&keyring_and_ssh_forwarding_populated(), 80, 24)
    );
}

#[test]
fn rail_snapshot_120x40_populated_keyring_and_ssh_forwarding() {
    insta::assert_snapshot!(
        "rail_120x40_populated_keyring_and_ssh_forwarding",
        draw(&keyring_and_ssh_forwarding_populated(), 120, 40)
    );
}

#[test]
fn rail_snapshot_80x24_empty() {
    insta::assert_snapshot!("rail_80x24_empty", draw(&info("bubblewrap"), 80, 24));
}

#[test]
fn rail_snapshot_80x24_populated() {
    insta::assert_snapshot!("rail_80x24_populated", draw(&populated(), 80, 24));
}

#[test]
fn rail_snapshot_120x40_empty() {
    insta::assert_snapshot!("rail_120x40_empty", draw(&info("bubblewrap"), 120, 40));
}

#[test]
fn rail_snapshot_120x40_populated() {
    insta::assert_snapshot!("rail_120x40_populated", draw(&populated(), 120, 40));
}

#[test]
fn rail_snapshot_180x50_empty() {
    insta::assert_snapshot!("rail_180x50_empty", draw(&info("bubblewrap"), 180, 50));
}

#[test]
fn rail_snapshot_180x50_populated() {
    insta::assert_snapshot!("rail_180x50_populated", draw(&populated(), 180, 50));
}

fn mcp_entry(
    name: &str,
    provenance: McpProvenance,
    availability: McpAvailability,
    shadowed_workspace: bool,
) -> McpTrustEntry {
    McpTrustEntry {
        name: name.to_string(),
        provenance,
        availability,
        shadowed_workspace,
    }
}

fn with_mcp(servers: Vec<McpTrustEntry>) -> TrustInfo {
    let mut info = populated();
    info.mcp_servers = servers;
    info
}

#[test]
fn rail_snapshot_mcp_user_server_available() {
    let info = with_mcp(vec![mcp_entry(
        "docs",
        McpProvenance::User,
        McpAvailability::Available,
        false,
    )]);
    let text = draw(&info, 80, 70);
    assert!(text.contains("MCP SERVERS"), "{text}");
    assert!(text.contains("docs"), "{text}");
    assert!(text.contains("[U]"), "{text}");
    assert!(text.contains("available"), "{text}");
    insta::assert_snapshot!("rail_mcp_user_server_available", text);
}

#[test]
fn rail_snapshot_mcp_workspace_server_available() {
    let info = with_mcp(vec![mcp_entry(
        "team",
        McpProvenance::Workspace,
        McpAvailability::Available,
        false,
    )]);
    let text = draw(&info, 80, 70);
    assert!(text.contains("MCP SERVERS"), "{text}");
    assert!(text.contains("team"), "{text}");
    assert!(text.contains("[W]"), "{text}");
    assert!(text.contains("available"), "{text}");
    insta::assert_snapshot!("rail_mcp_workspace_server_available", text);
}

#[test]
fn rail_snapshot_mcp_unavailable_server_with_reason() {
    let info = with_mcp(vec![mcp_entry(
        "broken",
        McpProvenance::User,
        McpAvailability::Unavailable("spawn failed: python3 missing".to_string()),
        false,
    )]);
    let text = draw(&info, 80, 70);
    assert!(text.contains("MCP SERVERS"), "{text}");
    assert!(text.contains("broken"), "{text}");
    assert!(text.contains("unavailable"), "{text}");
    assert!(text.contains("spawn failed"), "{text}");
    insta::assert_snapshot!("rail_mcp_unavailable_server", text);
}

fn shadowed_collision_servers() -> Vec<McpTrustEntry> {
    vec![
        mcp_entry(
            "team",
            McpProvenance::User,
            McpAvailability::Available,
            true,
        ),
        mcp_entry(
            "team",
            McpProvenance::Workspace,
            McpAvailability::Unavailable("shadowed by user-configured server `team`".to_string()),
            false,
        ),
    ]
}

#[test]
fn rail_snapshot_mcp_shadowed_workspace_collision() {
    let info = with_mcp(shadowed_collision_servers());
    let text = draw(&info, 80, 70);
    let flat = text
        .replace('│', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(text.contains("MCP SERVERS"), "{text}");
    assert!(flat.contains("team [U] available"), "{text}");
    assert!(
        flat.contains("shadows workspace, untrusted entry"),
        "{text}"
    );
    assert!(flat.contains("[W]"), "{text}");
    assert!(
        !flat.contains("[user]") && !flat.contains("[workspace]"),
        "the rail carries tags, not the CLI's full labels: {text}"
    );
    assert!(
        flat.contains("shadowed by user-configured server `team`"),
        "{text}"
    );
    insta::assert_snapshot!("rail_mcp_shadowed_collision", text);
}

#[test]
fn rail_snapshot_mcp_shadowed_collision_wide() {
    let info = with_mcp(shadowed_collision_servers());
    let text = draw(&info, 180, 80);
    let flat = text
        .replace('│', " ")
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ");
    assert!(
        flat.contains("↳ shadows workspace, untrusted entry"),
        "{text}"
    );
    assert!(flat.contains("team [W] unavailable"), "{text}");
    assert!(
        flat.contains("shadowed by user-configured server `team`"),
        "{text}"
    );
    insta::assert_snapshot!("rail_mcp_shadowed_collision_wide", text);
}

#[test]
fn rail_snapshot_mcp_empty_unconfigured_omits_section() {
    let info = info("bubblewrap");
    let text = draw(&info, 80, 70);
    assert!(!text.contains("MCP SERVERS"), "{text}");
    assert!(!draw(&populated(), 80, 70).contains("MCP SERVERS"));
    let rail = plan(Rect::new(0, 0, 40, 70), &info);
    assert!(!rail.cards.iter().any(|card| card.key == KEY_MCP));
    insta::assert_snapshot!("rail_mcp_empty_unconfigured", text);
}

#[test]
fn mcp_card_plans_between_instructions_and_skills_without_overlap() {
    let info = with_mcp(vec![
        mcp_entry(
            "docs",
            McpProvenance::User,
            McpAvailability::Available,
            false,
        ),
        mcp_entry(
            "team",
            McpProvenance::Workspace,
            McpAvailability::Unavailable("spawn failed".to_string()),
            false,
        ),
        mcp_entry(
            "shared",
            McpProvenance::User,
            McpAvailability::Available,
            true,
        ),
    ]);
    let area = Rect::new(4, 1, 40, 90);
    let rail = plan(area, &info);
    let keys: Vec<&str> = rail.cards.iter().map(|card| card.key).collect();
    assert_eq!(
        keys,
        vec![
            KEY_POSTURE,
            KEY_TELEMETRY,
            KEY_PROVENANCE,
            KEY_INSTRUCTIONS,
            KEY_MCP,
            KEY_SKILLS
        ]
    );
    for pair in rail.cards.windows(2) {
        assert!(
            pair[0].rect.bottom() <= pair[1].rect.y,
            "{} overlaps {}",
            pair[0].key,
            pair[1].key
        );
    }
    let mcp = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_MCP)
        .expect("MCP card");
    assert_eq!(
        mcp.accent,
        Rgba::from_color(theme::WARN).unwrap(),
        "untrusted/unavailable MCP entries use the warning accent"
    );
}

#[test]
fn mcp_card_accent_is_healthy_for_available_user_servers_only() {
    let user_only = with_mcp(vec![mcp_entry(
        "docs",
        McpProvenance::User,
        McpAvailability::Available,
        false,
    )]);
    let rail = plan(Rect::new(0, 0, 40, 90), &user_only);
    let accent = rail
        .cards
        .iter()
        .find(|card| card.key == KEY_MCP)
        .expect("MCP card")
        .accent;
    assert_eq!(accent, Rgba::from_color(theme::HEALTHY).unwrap());
}

#[test]
fn mcp_unknown_availability_falls_back_gracefully() {
    let info = with_mcp(vec![mcp_entry(
        "pending",
        McpProvenance::User,
        McpAvailability::Unknown,
        false,
    )]);
    let text = draw(&info, 80, 70);
    assert!(text.contains("MCP SERVERS"), "{text}");
    assert!(text.contains("pending"), "{text}");
    assert!(text.contains("unknown"), "{text}");
}

fn with_control_plane(origin: PeerOrigin, method: Option<Method>) -> TrustInfo {
    let mut info = populated();
    let mut posture = ControlPlanePosture {
        last: Some(ControlPlaneCaller {
            identity: crate::ctl::PeerIdentity {
                origin,
                pid: Some(4321),
                uid: 1000,
            },
            method,
        }),
        ..ControlPlanePosture::default()
    };
    match origin {
        PeerOrigin::Host => posture.host_calls = 2,
        PeerOrigin::Sandbox => posture.sandbox_calls = 1,
        PeerOrigin::Unknown => posture.unknown_calls = 1,
    }
    info.control_plane = posture;
    info
}

#[test]
fn control_plane_card_is_omitted_until_a_caller_is_recorded() {
    let rail = plan(Rect::new(0, 0, 40, 90), &populated());
    assert!(
        !rail.cards.iter().any(|card| card.key == KEY_CONTROL),
        "unobserved control plane must not add a rail card"
    );
}

#[test]
fn control_plane_card_renders_latest_caller_origin_and_method() {
    let info = with_control_plane(PeerOrigin::Sandbox, Some(Method::McpCall));
    let text = draw(&info, 80, 70);
    assert!(text.contains("CONTROL PLANE"), "{text}");
    assert!(text.contains("SANDBOX"), "{text}");
    assert!(text.contains("mcp_call"), "{text}");
    assert!(text.contains("sandbox 1"), "{text}");

    let rail = plan(Rect::new(0, 0, 40, 90), &info);
    assert!(rail.cards.iter().any(|card| card.key == KEY_CONTROL));
    assert!(rail
        .cards
        .windows(2)
        .all(|pair| pair[0].rect.bottom() <= pair[1].rect.y));
    insta::assert_snapshot!("rail_control_plane_sandbox_caller", text);
}

#[test]
fn control_plane_card_labels_host_caller() {
    let info = with_control_plane(PeerOrigin::Host, Some(Method::Compact));
    let text = draw(&info, 80, 70);
    assert!(text.contains("CONTROL PLANE"), "{text}");
    assert!(text.contains("HOST"), "{text}");
    assert!(text.contains("compact"), "{text}");
}

#[test]
fn narrow_and_short_rails_never_panic() {
    for (width, height) in [(12u16, 3u16), (20, 8), (24, 12), (34, 20), (40, 30)] {
        let text = draw(&populated(), width, height);
        assert_eq!(text.lines().count(), height as usize);
    }
}
