use std::time::{Duration, Instant};

use super::*;
use crate::config::Config;
use crate::preview::{push_tray_item, resolve_tray_dir};
use crate::protocol::{FrameData, PaneSurfaceFrame, PaneSurfacePane, SurfaceRect};
use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};

fn test_shell_with_lines(cwd: &std::path::Path, lines: &[&str]) -> ClientShellState {
    let mut config = Config::default();
    config.ui.preview.enabled = true;
    config.ui.preview.hover_delay_ms = 250;
    config.ui.preview.close_delay_ms = 350;
    let mut state = ClientShellState::new(ClientShellConfig::from_config(&config));

    let mut snap = snapshot();
    snap.workspaces[0].new_workspace_cwd = cwd.display().to_string();
    snap.panes[0].cwd = Some(cwd.display().to_string());
    state.set_snapshot(Box::new(snap));

    let width: u16 = 76;
    let height: u16 = 22;
    let mut padded: Vec<String> = Vec::with_capacity(usize::from(height));
    for r in 0..usize::from(height) {
        let mut line = lines.get(r).copied().unwrap_or("").to_owned();
        while line.chars().count() < usize::from(width) {
            line.push(' ');
        }
        padded.push(line.chars().take(usize::from(width)).collect());
    }
    let line_refs: Vec<&str> = padded.iter().map(String::as_str).collect();
    let surface_buffer = Buffer::with_lines(line_refs);
    let surf = PaneSurfaceFrame {
        boot_id: "boot-1".into(),
        projection_revision: 1,
        surface_revision: 1,
        frame: FrameData::from_ratatui_buffer_with_hyperlinks(&surface_buffer, None, &[]),
        panes: vec![PaneSurfacePane {
            pane_id: "pane_1".into(),
            content_revision: 0,
            rect: SurfaceRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            inner_rect: SurfaceRect {
                x: 0,
                y: 0,
                width,
                height,
            },
            scrollbar_rect: None,
            scroll: None,
            focused: true,
            mouse_reporting: false,
            sgr_pixel_mouse: false,
            alternate_screen_active: false,
            pixel_width: 0,
            pixel_height: 0,
        }],
        splits: Vec::new(),
        popup: None,
        graphics: crate::protocol::SurfaceGraphicsScene::default(),
    };
    state.set_pane_surface(surf);
    state.compose(106, 26).unwrap();
    state
}

fn frame_text(frame: &FrameData) -> String {
    let mut out = String::new();
    for y in 0..usize::from(frame.height) {
        for x in 0..usize::from(frame.width) {
            out.push_str(&frame.cells[y * usize::from(frame.width) + x].symbol);
        }
        out.push('\n');
    }
    out
}

static TRAY_TEST_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn wikipedia_hover_opens_card_allows_scroll_and_recursive_navigation() {
    let _tray_guard = TRAY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!(
        "herdr-wiki-preview-e2e-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let child = dir.join("child.md");
    std::fs::write(&child, "# Child Article\nDeep details live here.\n").unwrap();

    let mut parent_body = String::from("# Parent Article\nSee [child doc](child.md) for more.\n");
    for i in 1..=40 {
        parent_body.push_str(&format!("Paragraph line number {i}\n"));
    }
    let parent = dir.join("notes.md");
    std::fs::write(&parent, &parent_body).unwrap();

    let mut state = test_shell_with_lines(&dir, &["Open notes.md to inspect"]);
    if let Some(pane_id) = state.focused_pane_id() {
        let _ = crate::preview::clear_tray(&resolve_tray_dir(), &pane_id);
    }
    let pane_rect = state.hits.panes[0].inner_rect;

    // 1. Move pointer over `notes.md` (pure hover, no Ctrl needed).
    let move_over = MouseEvent {
        kind: MouseEventKind::Moved,
        column: pane_rect.x + 7,
        row: pane_rect.y,
        modifiers: KeyModifiers::NONE,
    };
    let outcome = state.handle_raw_events(vec![RawInputEvent::Mouse(move_over)]);
    assert!(outcome.repaint, "hovering a file should paint underline feedback");
    assert!(state.preview.card.is_none(), "card waits for hover delay");

    // 2. Advance past 250ms hover delay -> compact Wikipedia card opens without sidebar.
    let deadline = state.preview_next_deadline().expect("hover deadline");
    assert!(state.tick_preview(deadline + Duration::from_millis(5)));
    let card = state.preview.card.as_ref().expect("card should open after hover delay");
    assert!(!card.show_sidebar, "hover card should stay compact without sidebar");

    let frame = state.compose(106, 26).unwrap();
    let rendered = frame_text(&frame);
    assert!(rendered.contains("notes.md"), "header should show file name");
    assert!(rendered.contains("Parent Article"), "body should render Markdown heading");

    // 3. Move mouse inside the floating card and scroll down with wheel.
    let card_outer = state.preview.card.as_ref().unwrap().hits.outer;
    let inside_col = card_outer.x + 3;
    let inside_row = card_outer.y + 3;
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Moved,
        column: inside_col,
        row: inside_row,
        modifiers: KeyModifiers::NONE,
    })]);
    assert!(
        state.preview.card.as_ref().unwrap().close_deadline.is_none(),
        "entering card cancels close timer"
    );

    let scroll_outcome = state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::ScrollDown,
        column: inside_col,
        row: inside_row,
        modifiers: KeyModifiers::NONE,
    })]);
    assert!(scroll_outcome.repaint);
    assert!(
        state.preview.card.as_ref().unwrap().scroll_y > 0,
        "wheel inside card should scroll card content"
    );
    assert!(
        scroll_outcome.requests.is_empty(),
        "wheel inside card must not leak to underlying pane"
    );

    // 4. Scroll back to top, click the internal link to `child.md`, then go back with Backspace.
    state.preview.card.as_mut().unwrap().scroll_y = 0;
    state.compose(106, 26).unwrap();
    let (link_rect, _) = state.preview.card.as_ref().unwrap().hits.link_hits[0];
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: link_rect.x,
        row: link_rect.y,
        modifiers: KeyModifiers::NONE,
    })]);
    let child_frame = state.compose(106, 26).unwrap();
    assert!(frame_text(&child_frame).contains("Child Article"));
    assert_eq!(state.preview.card.as_ref().unwrap().history.len(), 2);

    // Backspace goes back to `notes.md`.
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Backspace,
        KeyModifiers::NONE,
    ))]);
    let back_frame = state.compose(106, 26).unwrap();
    assert!(frame_text(&back_frame).contains("Parent Article"));
    assert_eq!(state.preview.card.as_ref().unwrap().history_idx, 0);

    // 5. Pin (`p`) and click outside -> card stays open and unfocused so chat can be typed into.
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Char('p'),
        KeyModifiers::NONE,
    ))]);
    assert!(state.preview.card.as_ref().unwrap().pinned);
    state.handle_raw_events(vec![RawInputEvent::Mouse(MouseEvent {
        kind: MouseEventKind::Down(MouseButton::Left),
        column: pane_rect.x,
        row: pane_rect.y,
        modifiers: KeyModifiers::NONE,
    })]);
    assert!(state.preview.card.is_some(), "pinned card stays open after outside click");
    assert!(!state.preview.card.as_ref().unwrap().has_keyboard_focus());

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn keyboard_f8_master_detail_inspector_browses_live_and_zooms_png() {
    let _tray_guard = TRAY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!(
        "herdr-wiki-preview-img-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();

    let img_path = dir.join("shot.png");
    let mut png_bytes = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut png_bytes, 8, 8);
        enc.set_color(png::ColorType::Rgba);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        writer.write_image_data(&vec![180u8; 8 * 8 * 4]).unwrap();
    }
    std::fs::write(&img_path, &png_bytes).unwrap();
    let other_path = dir.join("readme.md");
    std::fs::write(&other_path, "# Readme\nDetails inside readme.\n").unwrap();

    // Put shot.png on a lower (more recent) line than readme.md, plus /dev/null noise.
    let mut state = test_shell_with_lines(
        &dir,
        &[
            "Older: readme.md and /dev/null",
            "Latest artifact: shot.png",
        ],
    );
    if let Some(pane_id) = state.focused_pane_id() {
        let _ = crate::preview::clear_tray(&resolve_tray_dir(), &pane_id);
    }

    // Press F8 -> opens Master-Detail split card directly with latest file (`shot.png`) active!
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::F(8),
        KeyModifiers::NONE,
    ))]);
    let card = state.preview.card.as_ref().expect("F8 opens Master-Detail card");
    assert!(card.show_sidebar);
    assert_eq!(card.entries.len(), 2, "/dev/null must be filtered out");
    assert_eq!(card.doc.kind, crate::preview::PreviewKind::Image, "most recent file (shot.png) opens first");

    // Down arrow previews `readme.md` live immediately without leaving the list.
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Down,
        KeyModifiers::NONE,
    ))]);
    assert_eq!(
        state.preview.card.as_ref().unwrap().doc.kind,
        crate::preview::PreviewKind::Markdown
    );

    // Up arrow returns to `shot.png`, Enter focuses right viewer, `+` zooms, `m` toggles quadrant.
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Up,
        KeyModifiers::NONE,
    ))]);
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Enter,
        KeyModifiers::NONE,
    ))]);
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Char('+'),
        KeyModifiers::NONE,
    ))]);
    state.handle_raw_events(vec![RawInputEvent::Key(crate::input::TerminalKey::new(
        KeyCode::Char('m'),
        KeyModifiers::NONE,
    ))]);
    let card = state.preview.card.as_ref().unwrap();
    assert!(card.image_zoom > 1.2);
    assert_eq!(card.image_mode, crate::preview::ImageRenderMode::Quadrant);

    let frame = state.compose(106, 26).unwrap();
    let rendered = frame_text(&frame);
    assert!(rendered.contains("shot.png"));
    assert!(rendered.contains("readme.md"));
    assert!(rendered.contains("quadrant"));

    let _ = std::fs::remove_dir_all(&dir);
}

#[test]
fn agent_tray_open_seq_triggers_preview_card_automatically() {
    let _tray_guard = TRAY_TEST_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let dir = std::env::temp_dir().join(format!(
        "herdr-wiki-preview-tray-e2e-{}",
        std::process::id()
    ));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    let doc = dir.join("report.md");
    std::fs::write(&doc, "# Agent Report\nEverything passed.\n").unwrap();

    let mut state = test_shell_with_lines(&dir, &["Agent working..."]);
    let pane_id = state.focused_pane_id().unwrap();
    let tray_dir = resolve_tray_dir();
    let _ = crate::preview::clear_tray(&tray_dir, &pane_id);

    let t0 = Instant::now();
    state.tick_preview(t0);
    assert!(state.preview.card.is_none());

    push_tray_item(
        &tray_dir,
        &pane_id,
        doc.display().to_string(),
        Some("QA Report".into()),
        Some("Auto pushed by agent".into()),
        None,
        None,
        true,
    )
    .unwrap();

    assert!(state.tick_preview(t0 + Duration::from_millis(300)));
    let card = state.preview.card.as_ref().expect("auto-opened tray card");
    assert!(card.pinned);
    let frame = state.compose(106, 26).unwrap();
    let rendered = frame_text(&frame);
    assert!(rendered.contains("QA Report"));
    assert!(rendered.contains("Agent Report"));

    let _ = crate::preview::clear_tray(&tray_dir, &pane_id);
    let _ = std::fs::remove_dir_all(&dir);
}
