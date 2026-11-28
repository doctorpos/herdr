//! Wikipedia-style floating preview card & Master-Detail inspector for
//! `ClientShellState`.
//!
//! Two unified entry points, one clean floating widget:
//! - Mouse hover (~250ms) over any file, image, folder, or link in a pane opens
//!   a compact Wikipedia-style popover near the pointer with bridge hysteresis.
//! - Keyboard (`F8` / `prefix+i`) opens the same card in Master-Detail mode:
//!   a clean sidebar listing agent-pushed attachments and recent pane files on
//!   the left, with live rich preview (images, Markdown, code, diffs, folders)
//!   on the right. No intrusive letter badges stamped over chat text.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use unicode_width::{UnicodeWidthChar, UnicodeWidthStr};

use super::*;
use crate::config::{PreviewConfig, PreviewImageModeConfig, PreviewTriggerConfig};
use crate::preview::image_render::is_image_extension;
use crate::preview::{
    detect_reference_at, load_tray, render_image_grid, resolve_tray_dir, scan_pane_references,
    tray_mtime, ImageRenderMode, PaneReference, PreviewCache, PreviewDocument, PreviewKind,
    PreviewLocation, PreviewTarget, PreviewTokenStyle, ReferenceSpan,
};

const TRAY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MIN_CARD_WIDTH: u16 = 36;
const MIN_CARD_HEIGHT: u16 = 10;
const MAX_LIST_ITEMS: usize = 40;

#[derive(Clone, Debug)]
struct HoverCandidate {
    pane_id: String,
    inner_rect: Rect,
    reference: PaneReference,
    open_at: Instant,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum PreviewFocus {
    None,
    List,
    Filter,
    Viewer,
}

#[derive(Clone, Debug)]
pub(super) struct PreviewListEntry {
    pub(super) location: PreviewLocation,
    pub(super) label: String,
    pub(super) from_tray: bool,
    pub(super) anchor_spans: Vec<ReferenceSpan>,
    pub(super) anchor_screen: (u16, u16),
}

#[derive(Clone, Debug, Default)]
pub(super) struct PreviewCardHits {
    pub(super) outer: Rect,
    pub(super) list_area: Rect,
    pub(super) viewer_area: Rect,
    pub(super) title_bar: Rect,
    pub(super) btn_sidebar: Rect,
    pub(super) btn_back: Rect,
    pub(super) btn_forward: Rect,
    pub(super) btn_pin: Rect,
    pub(super) btn_expand: Rect,
    pub(super) btn_close: Rect,
    pub(super) list_rows: Vec<(Rect, usize)>,
    pub(super) link_hits: Vec<(Rect, usize)>,
}

#[derive(Clone, Debug)]
struct PreviewDrag {
    grab_dx: u16,
    grab_dy: u16,
}

#[derive(Clone, Debug)]
pub(super) struct PreviewCardState {
    pub(super) pane_id: String,
    pub(super) anchor_screen: (u16, u16),
    pub(super) anchor_spans: Vec<ReferenceSpan>,
    pub(super) anchor_pane_rect: Rect,
    pub(super) entries: Vec<PreviewListEntry>,
    pub(super) selected_entry: usize,
    pub(super) list_scroll: usize,
    pub(super) show_sidebar: bool,
    pub(super) filter_query: String,
    pub(super) focus: PreviewFocus,
    pub(super) history: Vec<PreviewLocation>,
    pub(super) history_idx: usize,
    pub(super) doc: PreviewDocument,
    pub(super) scroll_y: usize,
    pub(super) scroll_x: usize,
    pub(super) selected_link: Option<usize>,
    pub(super) pinned: bool,
    pub(super) expanded: bool,
    pub(super) manual_pos: Option<(u16, u16)>,
    pub(super) close_deadline: Option<Instant>,
    pub(super) image_zoom: f32,
    pub(super) image_pan_x: f32,
    pub(super) image_pan_y: f32,
    pub(super) image_mode: ImageRenderMode,
    pub(super) hits: PreviewCardHits,
    drag: Option<PreviewDrag>,
}

impl PreviewCardState {
    pub(super) fn has_keyboard_focus(&self) -> bool {
        self.focus != PreviewFocus::None
    }

    fn filtered_indices(&self) -> Vec<usize> {
        let q = self.filter_query.trim().to_ascii_lowercase();
        if q.is_empty() {
            return (0..self.entries.len()).collect();
        }
        self.entries
            .iter()
            .enumerate()
            .filter(|(_, entry)| {
                entry.label.to_ascii_lowercase().contains(&q)
                    || entry
                        .location
                        .target
                        .path()
                        .is_some_and(|p| p.to_string_lossy().to_ascii_lowercase().contains(&q))
            })
            .map(|(i, _)| i)
            .collect()
    }
}

#[derive(Default)]
pub(super) struct ClientPreviewState {
    hover: Option<HoverCandidate>,
    pub(super) card: Option<PreviewCardState>,
    cache: PreviewCache,
    last_tray_poll: Option<Instant>,
    observed_tray_pane: Option<String>,
    observed_tray_mtime: Option<SystemTime>,
    observed_open_seq: u64,
}

impl ClientPreviewState {
    pub(super) fn is_visible(&self) -> bool {
        self.card.is_some()
            || self
                .hover
                .as_ref()
                .is_some_and(|h| !h.reference.spans.is_empty())
    }

    pub(super) fn blocks_fast_patch(&self) -> bool {
        self.card.is_some() || self.hover.is_some()
    }

    pub(super) fn next_deadline(&self) -> Option<Instant> {
        let mut earliest: Option<Instant> = None;
        if let Some(hover) = &self.hover {
            earliest = Some(earliest.map_or(hover.open_at, |e| e.min(hover.open_at)));
        }
        if let Some(card) = &self.card {
            if let Some(close) = card.close_deadline {
                earliest = Some(earliest.map_or(close, |e| e.min(close)));
            }
        }
        earliest
    }

    pub(super) fn clear_all(&mut self) -> bool {
        let had = self.is_visible();
        self.hover = None;
        self.card = None;
        had
    }

    pub(super) fn clear_transient(&mut self) -> bool {
        let mut changed = false;
        if self.hover.take().is_some() {
            changed = true;
        }
        if self.card.as_ref().is_some_and(|c| !c.pinned) {
            self.card = None;
            changed = true;
        }
        changed
    }
}

impl ClientShellState {
    pub(super) fn preview_allowed(&self) -> bool {
        self.config.preview.enabled
            && self.config.preview.trigger != PreviewTriggerConfig::Off
            && self.mode == ClientShellMode::Terminal
            && self.overlay.is_none()
            && self.popup_terminal_id.is_none()
            && self.outer_focused != Some(false)
            && self.chrome_drag.is_none()
            && self.pane_mouse_gesture.is_none()
    }

    pub(super) fn preview_next_deadline(&self) -> Option<Instant> {
        self.preview.next_deadline()
    }

    pub(super) fn preview_blocks_patch(&self) -> bool {
        self.preview.blocks_fast_patch()
    }

    pub(super) fn clear_preview_transient(&mut self) -> bool {
        self.preview.clear_transient()
    }

    fn pane_cwd(&self, pane_id: &str) -> Option<PathBuf> {
        let snapshot = self.snapshot.as_deref()?;
        if let Some(pane) = snapshot.panes.iter().find(|p| p.pane_id == pane_id) {
            if let Some(cwd) = pane.cwd.as_deref().filter(|s| !s.is_empty()) {
                return Some(PathBuf::from(cwd));
            }
        }
        snapshot
            .focused_workspace_id
            .as_deref()
            .and_then(|ws_id| snapshot.workspaces.iter().find(|w| w.workspace_id == ws_id))
            .map(|w| w.new_workspace_cwd.as_str())
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
    }

    fn default_image_mode(&self) -> ImageRenderMode {
        match self.config.preview.image_mode {
            PreviewImageModeConfig::HalfBlock => ImageRenderMode::HalfBlock,
            PreviewImageModeConfig::Quadrant => ImageRenderMode::Quadrant,
        }
    }

    /// Collects unified preview entries for a pane: agent tray items first
    /// (newest first), then deduplicated visible pane references bottom-to-top.
    fn collect_pane_entries(&self, pane_id: &str, inner_rect: Rect) -> Vec<PreviewListEntry> {
        let mut entries = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();

        let tray = load_tray(&resolve_tray_dir(), pane_id);
        for item in tray.items.iter().rev() {
            let loc = tray_item_to_location(item);
            let key = target_key(&loc.target);
            if seen.insert(key) {
                let label = loc.display_title();
                entries.push(PreviewListEntry {
                    location: loc,
                    label,
                    from_tray: true,
                    anchor_spans: Vec::new(),
                    anchor_screen: (
                        inner_rect.x.saturating_add(inner_rect.width / 2),
                        inner_rect.y.saturating_add(1),
                    ),
                });
            }
        }

        let cwd = self.pane_cwd(pane_id);
        if let Some(surface) = self.pane_surface.as_ref() {
            if let Some(pane) = surface.panes.iter().find(|p| p.pane_id == pane_id) {
                let refs = scan_pane_references(
                    &surface.frame,
                    pane.inner_rect,
                    cwd.as_deref(),
                    MAX_LIST_ITEMS,
                );
                for reference in refs {
                    let key = target_key(&reference.target);
                    if seen.insert(key) {
                        let (ac, ar) = reference.anchor_cell();
                        let loc = PreviewLocation {
                            target: reference.target,
                            title: None,
                            note: None,
                        };
                        let label = loc.display_title();
                        entries.push(PreviewListEntry {
                            location: loc,
                            label,
                            from_tray: false,
                            anchor_spans: reference.spans,
                            anchor_screen: (
                                inner_rect.x.saturating_add(ac),
                                inner_rect.y.saturating_add(ar),
                            ),
                        });
                    }
                }
            }
        }

        entries.truncate(MAX_LIST_ITEMS);
        entries
    }

    /// Opens or toggles the Master-Detail preview inspector (`F8` / `prefix+i`).
    pub(super) fn toggle_preview_picker(&mut self) -> bool {
        if !self.config.preview.enabled {
            return false;
        }
        if let Some(card) = self.preview.card.as_mut() {
            if card.has_keyboard_focus() {
                if !card.pinned {
                    self.preview.card = None;
                } else {
                    card.focus = PreviewFocus::None;
                }
            } else {
                card.show_sidebar = !card.entries.is_empty();
                card.focus = if card.show_sidebar {
                    PreviewFocus::List
                } else {
                    PreviewFocus::Viewer
                };
                card.close_deadline = None;
            }
            return true;
        }

        let Some(pane_id) = self.focused_pane_id() else {
            return false;
        };
        let Some(hit) = self
            .hits
            .panes
            .iter()
            .find(|hit| hit.pane_id == pane_id)
            .cloned()
        else {
            return false;
        };

        let entries = self.collect_pane_entries(&pane_id, hit.inner_rect);
        if entries.is_empty() {
            self.set_endpoint_error("no previewable files or images found in the active pane");
            return true;
        }

        let first = entries[0].clone();
        let show_sidebar = entries.len() > 1;
        let focus = if show_sidebar {
            PreviewFocus::List
        } else {
            PreviewFocus::Viewer
        };
        self.open_preview_card(
            pane_id,
            first.anchor_screen,
            first.anchor_spans,
            hit.inner_rect,
            first.location,
            entries,
            0,
            show_sidebar,
            false,
            focus,
        );
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn open_preview_card(
        &mut self,
        pane_id: String,
        anchor_screen: (u16, u16),
        anchor_spans: Vec<ReferenceSpan>,
        anchor_pane_rect: Rect,
        location: PreviewLocation,
        entries: Vec<PreviewListEntry>,
        selected_entry: usize,
        show_sidebar: bool,
        pinned: bool,
        focus: PreviewFocus,
    ) {
        let images_enabled = self.config.preview.images;
        let doc = self
            .preview
            .cache
            .get_or_load(&location.target, images_enabled);
        let initial_scroll = doc.initial_scroll;
        let selected_link = (!doc.links.is_empty()).then_some(0);
        let image_mode = self.default_image_mode();
        self.preview.hover = None;
        self.preview.card = Some(PreviewCardState {
            pane_id,
            anchor_screen,
            anchor_spans,
            anchor_pane_rect,
            entries,
            selected_entry,
            list_scroll: 0,
            show_sidebar,
            filter_query: String::new(),
            focus,
            history: vec![location],
            history_idx: 0,
            doc,
            scroll_y: initial_scroll,
            scroll_x: 0,
            selected_link,
            pinned,
            expanded: false,
            manual_pos: None,
            close_deadline: None,
            image_zoom: 1.0,
            image_pan_x: 0.5,
            image_pan_y: 0.5,
            image_mode,
            hits: PreviewCardHits::default(),
            drag: None,
        });
    }

    fn select_list_entry(&mut self, entry_idx: usize) {
        let entry = self
            .preview
            .card
            .as_ref()
            .and_then(|c| c.entries.get(entry_idx).cloned());
        let Some(entry) = entry else {
            return;
        };
        let images_enabled = self.config.preview.images;
        let doc = self
            .preview
            .cache
            .get_or_load(&entry.location.target, images_enabled);
        let Some(card) = self.preview.card.as_mut() else {
            return;
        };
        card.selected_entry = entry_idx;
        card.anchor_spans = entry.anchor_spans;
        card.history = vec![entry.location];
        card.history_idx = 0;
        card.scroll_y = doc.initial_scroll;
        card.scroll_x = 0;
        card.selected_link = (!doc.links.is_empty()).then_some(0);
        card.image_zoom = 1.0;
        card.image_pan_x = 0.5;
        card.image_pan_y = 0.5;
        card.doc = doc;
    }

    fn navigate_card_to(&mut self, location: PreviewLocation) {
        let images_enabled = self.config.preview.images;
        let doc = self
            .preview
            .cache
            .get_or_load(&location.target, images_enabled);
        let Some(card) = self.preview.card.as_mut() else {
            return;
        };
        card.history.truncate(card.history_idx + 1);
        card.history.push(location);
        card.history_idx = card.history.len() - 1;
        card.scroll_y = doc.initial_scroll;
        card.scroll_x = 0;
        card.selected_link = (!doc.links.is_empty()).then_some(0);
        card.image_zoom = 1.0;
        card.image_pan_x = 0.5;
        card.image_pan_y = 0.5;
        card.doc = doc;
    }

    fn navigate_card_history(&mut self, delta: isize) -> bool {
        let images_enabled = self.config.preview.images;
        let target_info = {
            let Some(card) = self.preview.card.as_ref() else {
                return false;
            };
            let next = card.history_idx as isize + delta;
            if next < 0 || next as usize >= card.history.len() {
                return false;
            }
            (next as usize, card.history[next as usize].target.clone())
        };
        let doc = self.preview.cache.get_or_load(&target_info.1, images_enabled);
        if let Some(card) = self.preview.card.as_mut() {
            card.history_idx = target_info.0;
            card.scroll_y = doc.initial_scroll;
            card.scroll_x = 0;
            card.selected_link = (!doc.links.is_empty()).then_some(0);
            card.image_zoom = 1.0;
            card.image_pan_x = 0.5;
            card.image_pan_y = 0.5;
            card.doc = doc;
            return true;
        }
        false
    }

    fn move_list_selection(&mut self, delta: isize) -> bool {
        let next_idx = {
            let Some(card) = self.preview.card.as_ref() else {
                return false;
            };
            let filtered = card.filtered_indices();
            if filtered.is_empty() {
                return false;
            }
            let pos = filtered
                .iter()
                .position(|&idx| idx == card.selected_entry)
                .unwrap_or(0);
            let next_pos = (pos as isize + delta).rem_euclid(filtered.len() as isize) as usize;
            filtered[next_pos]
        };
        self.select_list_entry(next_idx);
        true
    }

    /// Handles keyboard input when the preview card has focus.
    /// Returns `true` when the key was consumed by the preview card.
    pub(super) fn handle_preview_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) -> bool {
        let Some(focus) = self.preview.card.as_ref().map(|c| c.focus) else {
            return false;
        };

        if focus == PreviewFocus::None {
            if key.code == KeyCode::Esc && self.preview.card.as_ref().is_some_and(|c| !c.pinned) {
                self.preview.card = None;
                outcome.repaint = true;
                return true;
            }
            if !matches!(key.code, KeyCode::Modifier(_))
                && self.preview.card.as_ref().is_some_and(|c| !c.pinned)
            {
                self.preview.card = None;
                outcome.repaint = true;
            }
            return false;
        }

        // Filter input mode inside Master-Detail sidebar.
        if focus == PreviewFocus::Filter {
            match (key.code, key.modifiers) {
                (KeyCode::Esc, _) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.filter_query.clear();
                        card.focus = PreviewFocus::List;
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Enter, _) | (KeyCode::Down, _) => {
                    let first = self
                        .preview
                        .card
                        .as_ref()
                        .and_then(|c| c.filtered_indices().first().copied());
                    if let Some(card) = self.preview.card.as_mut() {
                        card.focus = PreviewFocus::List;
                    }
                    if let Some(idx) = first {
                        self.select_list_entry(idx);
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Backspace, _) => {
                    let first = {
                        let Some(card) = self.preview.card.as_mut() else {
                            return true;
                        };
                        card.filter_query.pop();
                        card.filtered_indices().first().copied()
                    };
                    if let Some(idx) = first {
                        self.select_list_entry(idx);
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Char(ch), KeyModifiers::NONE | KeyModifiers::SHIFT) => {
                    let first = {
                        let Some(card) = self.preview.card.as_mut() else {
                            return true;
                        };
                        card.filter_query.push(ch);
                        card.filtered_indices().first().copied()
                    };
                    if let Some(idx) = first {
                        self.select_list_entry(idx);
                    }
                    outcome.repaint = true;
                    return true;
                }
                _ => return true,
            }
        }

        // Master-Detail left sidebar navigation (`↑↓` previews live on the right!).
        if focus == PreviewFocus::List {
            match (key.code, key.modifiers) {
                (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => {
                    self.preview.card = None;
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                    outcome.repaint |= self.move_list_selection(1);
                    return true;
                }
                (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                    outcome.repaint |= self.move_list_selection(-1);
                    return true;
                }
                (KeyCode::Enter, KeyModifiers::NONE)
                | (KeyCode::Right, KeyModifiers::NONE)
                | (KeyCode::Char('l'), KeyModifiers::NONE)
                | (KeyCode::Tab, KeyModifiers::NONE) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.focus = PreviewFocus::Viewer;
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Char('/'), KeyModifiers::NONE) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.focus = PreviewFocus::Filter;
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Char('p'), KeyModifiers::NONE) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.pinned = !card.pinned;
                        card.close_deadline = None;
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Char('z'), KeyModifiers::NONE) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.expanded = !card.expanded;
                        card.manual_pos = None;
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Char('s'), KeyModifiers::NONE) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.show_sidebar = false;
                        card.focus = PreviewFocus::Viewer;
                    }
                    outcome.repaint = true;
                    return true;
                }
                (KeyCode::Char('i'), KeyModifiers::NONE) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        if card.pinned {
                            card.focus = PreviewFocus::None;
                            outcome.repaint = true;
                        }
                    }
                    return true;
                }
                _ => return true,
            }
        }

        // Right viewer focus (scrolling, zooming images, recursive links, history).
        let is_image = self
            .preview
            .card
            .as_ref()
            .is_some_and(|c| c.doc.kind == PreviewKind::Image);
        let page_step = self
            .preview
            .card
            .as_ref()
            .map(|c| usize::from(c.hits.viewer_area.height.saturating_sub(2).max(4)))
            .unwrap_or(10);

        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.preview.card = None;
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('s'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    if !card.entries.is_empty() {
                        card.show_sidebar = !card.show_sidebar;
                        if card.show_sidebar {
                            card.focus = PreviewFocus::List;
                        }
                    }
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('p'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.pinned = !card.pinned;
                    card.close_deadline = None;
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('z'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.expanded = !card.expanded;
                    card.manual_pos = None;
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('+' | '='), _) if is_image => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.image_zoom = (card.image_zoom * 1.35).min(6.0);
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('-'), _) if is_image => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.image_zoom = (card.image_zoom / 1.35).max(1.0);
                    if card.image_zoom <= 1.01 {
                        card.image_pan_x = 0.5;
                        card.image_pan_y = 0.5;
                    }
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('0'), KeyModifiers::NONE) if is_image => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.image_zoom = 1.0;
                    card.image_pan_x = 0.5;
                    card.image_pan_y = 0.5;
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('m'), KeyModifiers::NONE) if is_image => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.image_mode = card.image_mode.toggle();
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Down, KeyModifiers::NONE) | (KeyCode::Char('j'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    if is_image {
                        card.image_pan_y = (card.image_pan_y + 0.1).min(1.0);
                    } else {
                        scroll_card_vertical(card, 1);
                    }
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Up, KeyModifiers::NONE) | (KeyCode::Char('k'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    if is_image {
                        card.image_pan_y = (card.image_pan_y - 0.1).max(0.0);
                    } else {
                        scroll_card_vertical(card, -1);
                    }
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Left, KeyModifiers::NONE) | (KeyCode::Char('h'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    if is_image && card.image_zoom > 1.01 {
                        card.image_pan_x = (card.image_pan_x - 0.1).max(0.0);
                    } else if card.scroll_x > 0 {
                        card.scroll_x = card.scroll_x.saturating_sub(4);
                    } else if card.show_sidebar {
                        card.focus = PreviewFocus::List;
                    }
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Right, KeyModifiers::NONE) | (KeyCode::Char('l'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    if is_image {
                        card.image_pan_x = (card.image_pan_x + 0.1).min(1.0);
                    } else {
                        card.scroll_x = card.scroll_x.saturating_add(4);
                    }
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('d'), KeyModifiers::CONTROL) | (KeyCode::Char(' '), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    scroll_card_vertical(card, (page_step / 2).max(1) as isize);
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                if let Some(card) = self.preview.card.as_mut() {
                    scroll_card_vertical(card, -((page_step / 2).max(1) as isize));
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('g'), KeyModifiers::NONE) | (KeyCode::Home, _) => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.scroll_y = 0;
                    card.scroll_x = 0;
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('G'), _) | (KeyCode::End, _) => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.scroll_y = max_card_scroll_y(card);
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Tab, KeyModifiers::NONE) | (KeyCode::Char('n'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    cycle_card_link(card, 1);
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::BackTab, _) | (KeyCode::Char('N'), _) => {
                if let Some(card) = self.preview.card.as_mut() {
                    cycle_card_link(card, -1);
                }
                outcome.repaint = true;
                true
            }
            (KeyCode::Enter, KeyModifiers::NONE) => {
                let target = self.preview.card.as_ref().and_then(|card| {
                    let idx = card.selected_link?;
                    card.doc.links.get(idx).map(|l| PreviewLocation {
                        target: l.target.clone(),
                        title: None,
                        note: None,
                    })
                });
                if let Some(loc) = target {
                    self.navigate_card_to(loc);
                    outcome.repaint = true;
                }
                true
            }
            (KeyCode::Backspace, _) | (KeyCode::Left, KeyModifiers::ALT) => {
                if !self.navigate_card_history(-1) {
                    if let Some(card) = self.preview.card.as_mut() {
                        if card.show_sidebar {
                            card.focus = PreviewFocus::List;
                            outcome.repaint = true;
                        }
                    }
                } else {
                    outcome.repaint = true;
                }
                true
            }
            (KeyCode::Right, KeyModifiers::ALT) => {
                outcome.repaint |= self.navigate_card_history(1);
                true
            }
            (KeyCode::Char('.'), KeyModifiers::NONE) => {
                outcome.repaint |= self.move_list_selection(1);
                true
            }
            (KeyCode::Char(','), KeyModifiers::NONE) => {
                outcome.repaint |= self.move_list_selection(-1);
                true
            }
            (KeyCode::Char('i'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    if card.pinned {
                        card.focus = PreviewFocus::None;
                        outcome.repaint = true;
                    }
                }
                true
            }
            _ => true,
        }
    }

    /// Processes mouse events for the floating preview card (Wikipedia hover,
    /// bridge hysteresis, independent list/viewer scroll, dragging, clicks).
    pub(super) fn handle_preview_mouse(
        &mut self,
        mouse: MouseEvent,
        outcome: &mut ClientShellInput,
    ) -> bool {
        if !self.config.preview.enabled {
            return false;
        }
        let now = Instant::now();
        let point = (mouse.column, mouse.row);

        // Dragging title bar moves the floating card smoothly.
        if let Some(drag) = self.preview.card.as_ref().and_then(|c| c.drag.clone()) {
            match mouse.kind {
                MouseEventKind::Drag(MouseButton::Left) | MouseEventKind::Moved => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.manual_pos = Some((
                            mouse.column.saturating_sub(drag.grab_dx),
                            mouse.row.saturating_sub(drag.grab_dy),
                        ));
                    }
                    outcome.repaint = true;
                    return true;
                }
                MouseEventKind::Up(MouseButton::Left) => {
                    if let Some(card) = self.preview.card.as_mut() {
                        card.drag = None;
                    }
                    return true;
                }
                _ => return true,
            }
        }

        // Interaction while a preview card is open.
        if let Some(card_hits) = self.preview.card.as_ref().map(|c| c.hits.clone()) {
            let inside_card = contains(card_hits.outer, point);
            if inside_card {
                if let Some(card) = self.preview.card.as_mut() {
                    card.close_deadline = None;
                }
                let in_list =
                    !card_hits.list_area.is_empty() && contains(card_hits.list_area, point);
                match mouse.kind {
                    MouseEventKind::Moved => return true,
                    MouseEventKind::ScrollUp => {
                        if in_list {
                            outcome.repaint |= self.move_list_selection(-1);
                        } else if let Some(card) = self.preview.card.as_mut() {
                            if card.doc.kind == PreviewKind::Image {
                                if mouse.modifiers.contains(KeyModifiers::CONTROL) {
                                    card.image_zoom = (card.image_zoom * 1.25).min(6.0);
                                } else {
                                    card.image_pan_y = (card.image_pan_y - 0.1).max(0.0);
                                }
                            } else {
                                let lines = self.config.mouse_scroll_lines.max(1) as isize;
                                scroll_card_vertical(card, -lines);
                            }
                            outcome.repaint = true;
                        }
                        return true;
                    }
                    MouseEventKind::ScrollDown => {
                        if in_list {
                            outcome.repaint |= self.move_list_selection(1);
                        } else if let Some(card) = self.preview.card.as_mut() {
                            if card.doc.kind == PreviewKind::Image {
                                if mouse.modifiers.contains(KeyModifiers::CONTROL) {
                                    card.image_zoom = (card.image_zoom / 1.25).max(1.0);
                                } else {
                                    card.image_pan_y = (card.image_pan_y + 0.1).min(1.0);
                                }
                            } else {
                                let lines = self.config.mouse_scroll_lines.max(1) as isize;
                                scroll_card_vertical(card, lines);
                            }
                            outcome.repaint = true;
                        }
                        return true;
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if contains(card_hits.btn_close, point) {
                            self.preview.card = None;
                            outcome.repaint = true;
                            return true;
                        }
                        if contains(card_hits.btn_sidebar, point) {
                            if let Some(card) = self.preview.card.as_mut() {
                                if !card.entries.is_empty() {
                                    card.show_sidebar = !card.show_sidebar;
                                }
                            }
                            outcome.repaint = true;
                            return true;
                        }
                        if contains(card_hits.btn_pin, point) {
                            if let Some(card) = self.preview.card.as_mut() {
                                card.pinned = !card.pinned;
                                card.close_deadline = None;
                            }
                            outcome.repaint = true;
                            return true;
                        }
                        if contains(card_hits.btn_expand, point) {
                            if let Some(card) = self.preview.card.as_mut() {
                                card.expanded = !card.expanded;
                                card.manual_pos = None;
                            }
                            outcome.repaint = true;
                            return true;
                        }
                        if contains(card_hits.btn_back, point) {
                            outcome.repaint |= self.navigate_card_history(-1);
                            return true;
                        }
                        if contains(card_hits.btn_forward, point) {
                            outcome.repaint |= self.navigate_card_history(1);
                            return true;
                        }
                        if let Some((_, entry_idx)) = card_hits
                            .list_rows
                            .iter()
                            .find(|(rect, _)| contains(*rect, point))
                        {
                            self.select_list_entry(*entry_idx);
                            if let Some(card) = self.preview.card.as_mut() {
                                card.focus = PreviewFocus::List;
                            }
                            outcome.repaint = true;
                            return true;
                        }
                        if contains(card_hits.title_bar, point) {
                            if let Some(card) = self.preview.card.as_mut() {
                                card.pinned = true;
                                card.focus = PreviewFocus::Viewer;
                                card.drag = Some(PreviewDrag {
                                    grab_dx: mouse.column.saturating_sub(card_hits.outer.x),
                                    grab_dy: mouse.row.saturating_sub(card_hits.outer.y),
                                });
                            }
                            outcome.repaint = true;
                            return true;
                        }
                        if let Some((_, link_idx)) = card_hits
                            .link_hits
                            .iter()
                            .find(|(rect, _)| contains(*rect, point))
                        {
                            let target = self.preview.card.as_ref().and_then(|c| {
                                c.doc.links.get(*link_idx).map(|l| PreviewLocation {
                                    target: l.target.clone(),
                                    title: None,
                                    note: None,
                                })
                            });
                            if let Some(loc) = target {
                                if let Some(card) = self.preview.card.as_mut() {
                                    card.focus = PreviewFocus::Viewer;
                                }
                                self.navigate_card_to(loc);
                                outcome.repaint = true;
                            }
                            return true;
                        }
                        if let Some(card) = self.preview.card.as_mut() {
                            card.focus = if in_list {
                                PreviewFocus::List
                            } else {
                                PreviewFocus::Viewer
                            };
                        }
                        outcome.repaint = true;
                        return true;
                    }
                    MouseEventKind::Up(_) | MouseEventKind::Drag(_) => return true,
                    _ => return true,
                }
            } else {
                // Pointer outside open card.
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    if let Some(card) = self.preview.card.as_mut() {
                        if card.pinned {
                            if card.has_keyboard_focus() {
                                card.focus = PreviewFocus::None;
                                outcome.repaint = true;
                            }
                        } else {
                            self.preview.card = None;
                            outcome.repaint = true;
                        }
                    }
                } else if mouse.kind == MouseEventKind::Moved {
                    let on_anchor = self.preview.card.as_ref().is_some_and(|card| {
                        contains(card.anchor_pane_rect, point)
                            && card.anchor_spans.iter().any(|s| {
                                s.contains(
                                    mouse.column.saturating_sub(card.anchor_pane_rect.x),
                                    mouse.row.saturating_sub(card.anchor_pane_rect.y),
                                )
                            })
                    });
                    if let Some(card) = self.preview.card.as_mut() {
                        if !card.pinned && !card.has_keyboard_focus() {
                            if on_anchor {
                                card.close_deadline = None;
                            } else if card.close_deadline.is_none() {
                                card.close_deadline = Some(
                                    now + Duration::from_millis(self.config.preview.close_delay_ms),
                                );
                            }
                        }
                    }
                }
            }
        }

        // Hover / click trigger detection over pane content.
        if !self.preview_allowed() {
            if self.preview.hover.take().is_some() {
                outcome.repaint = true;
            }
            return false;
        }

        let trigger = self.config.preview.trigger;
        let should_probe_hover = match trigger {
            PreviewTriggerConfig::Hover => {
                mouse.kind == MouseEventKind::Moved && mouse.modifiers.is_empty()
            }
            PreviewTriggerConfig::CtrlHover => {
                mouse.kind == MouseEventKind::Moved
                    && mouse.modifiers.contains(KeyModifiers::CONTROL)
            }
            PreviewTriggerConfig::Click | PreviewTriggerConfig::Off => false,
        };

        let should_open_on_click = trigger == PreviewTriggerConfig::Click
            && mouse.kind == MouseEventKind::Down(MouseButton::Left)
            && mouse.modifiers.contains(KeyModifiers::ALT);

        if should_open_on_click {
            if let Some((pane_id, hit, reference)) = self.probe_reference_at_screen_point(point) {
                let entries = self.collect_pane_entries(&pane_id, hit.inner_rect);
                let sel = find_entry_index(&entries, &reference.target);
                let loc = PreviewLocation {
                    target: reference.target,
                    title: None,
                    note: None,
                };
                self.open_preview_card(
                    pane_id,
                    point,
                    reference.spans,
                    hit.inner_rect,
                    loc,
                    entries,
                    sel,
                    false,
                    false,
                    PreviewFocus::Viewer,
                );
                outcome.repaint = true;
                return true;
            }
            return false;
        }

        if !should_probe_hover {
            if mouse.kind != MouseEventKind::Moved && self.preview.hover.take().is_some() {
                outcome.repaint = true;
            }
            return false;
        }

        if self
            .preview
            .card
            .as_ref()
            .is_some_and(|c| c.pinned || c.has_keyboard_focus())
        {
            return false;
        }

        if let Some(hover) = self.preview.hover.as_ref() {
            if contains(hover.inner_rect, point) {
                let col = mouse.column.saturating_sub(hover.inner_rect.x);
                let row = mouse.row.saturating_sub(hover.inner_rect.y);
                if hover.reference.contains(col, row) {
                    return false;
                }
            }
        }

        if let Some((pane_id, hit, reference)) = self.probe_reference_at_screen_point(point) {
            if let Some(card) = self.preview.card.as_mut() {
                if card
                    .history
                    .get(card.history_idx)
                    .is_some_and(|loc| loc.target == reference.target)
                {
                    card.close_deadline = None;
                    return false;
                }
            }
            let delay = Duration::from_millis(self.config.preview.hover_delay_ms);
            self.preview.hover = Some(HoverCandidate {
                pane_id,
                inner_rect: hit.inner_rect,
                reference,
                open_at: now + delay,
            });
            outcome.repaint = true;
        } else if self.preview.hover.take().is_some() {
            outcome.repaint = true;
        }

        false
    }

    fn probe_reference_at_screen_point(
        &self,
        point: (u16, u16),
    ) -> Option<(String, PaneHit, PaneReference)> {
        let hit = self
            .hits
            .panes
            .iter()
            .find(|hit| contains(hit.inner_rect, point))?
            .clone();
        let surface = self.pane_surface.as_ref()?;
        let pane = surface.panes.iter().find(|p| p.pane_id == hit.pane_id)?;
        let col = point.0.saturating_sub(hit.inner_rect.x);
        let row = point.1.saturating_sub(hit.inner_rect.y);
        let cwd = self.pane_cwd(&hit.pane_id);
        let reference =
            detect_reference_at(&surface.frame, pane.inner_rect, cwd.as_deref(), col, row)?;
        Some((hit.pane_id.clone(), hit, reference))
    }

    /// Periodic timer hook: fires hover card after `hover_delay_ms`, closes
    /// unpinned cards after bridge `close_delay_ms`, and watches the pane tray.
    pub(crate) fn tick_preview(&mut self, now: Instant) -> bool {
        if !self.config.preview.enabled {
            return self.preview.clear_all();
        }
        let mut repaint = false;

        if self
            .preview
            .hover
            .as_ref()
            .is_some_and(|hover| now >= hover.open_at)
        {
            if let Some(hover) = self.preview.hover.take() {
                if self.preview_allowed() {
                    let (ac, ar) = hover.reference.anchor_cell();
                    let anchor = (
                        hover.inner_rect.x.saturating_add(ac),
                        hover.inner_rect.y.saturating_add(ar),
                    );
                    let entries = self.collect_pane_entries(&hover.pane_id, hover.inner_rect);
                    let sel = find_entry_index(&entries, &hover.reference.target);
                    let loc = PreviewLocation {
                        target: hover.reference.target,
                        title: None,
                        note: None,
                    };
                    self.open_preview_card(
                        hover.pane_id,
                        anchor,
                        hover.reference.spans,
                        hover.inner_rect,
                        loc,
                        entries,
                        sel,
                        false,
                        false,
                        PreviewFocus::None,
                    );
                    repaint = true;
                }
            }
        }

        if self.preview.card.as_ref().is_some_and(|card| {
            !card.pinned
                && !card.has_keyboard_focus()
                && card.close_deadline.is_some_and(|deadline| now >= deadline)
        }) {
            self.preview.card = None;
            repaint = true;
        }

        let due = self
            .preview
            .last_tray_poll
            .is_none_or(|last| now.saturating_duration_since(last) >= TRAY_POLL_INTERVAL);
        if due && self.overlay.is_none() && self.mode == ClientShellMode::Terminal {
            self.preview.last_tray_poll = Some(now);
            if let Some(pane_id) = self.focused_pane_id() {
                let dir = resolve_tray_dir();
                let mtime = tray_mtime(&dir, &pane_id);
                let pane_changed =
                    self.preview.observed_tray_pane.as_deref() != Some(pane_id.as_str());
                let mtime_changed = mtime != self.preview.observed_tray_mtime;

                if pane_changed {
                    self.preview.observed_tray_pane = Some(pane_id.clone());
                    self.preview.observed_tray_mtime = mtime;
                    let tray = load_tray(&dir, &pane_id);
                    self.preview.observed_open_seq = tray.open_seq;
                } else if mtime_changed {
                    self.preview.observed_tray_mtime = mtime;
                    let tray = load_tray(&dir, &pane_id);
                    if tray.open_seq > self.preview.observed_open_seq && !tray.items.is_empty() {
                        self.preview.observed_open_seq = tray.open_seq;
                        let idx = tray.active_index.min(tray.items.len().saturating_sub(1));
                        let item = tray.items[idx].clone();
                        if let Some(hit) = self
                            .hits
                            .panes
                            .iter()
                            .find(|h| h.pane_id == pane_id)
                            .cloned()
                        {
                            let entries = self.collect_pane_entries(&pane_id, hit.inner_rect);
                            let loc = tray_item_to_location(&item);
                            let sel = find_entry_index(&entries, &loc.target);
                            let anchor = (
                                hit.inner_rect.x.saturating_add(hit.inner_rect.width / 2),
                                hit.inner_rect.y.saturating_add(1),
                            );
                            let show_sidebar = tray.items.len() > 1;
                            self.open_preview_card(
                                pane_id,
                                anchor,
                                Vec::new(),
                                hit.inner_rect,
                                loc,
                                entries,
                                sel,
                                show_sidebar,
                                true,
                                PreviewFocus::None,
                            );
                            repaint = true;
                        }
                    }
                }
            }
        }

        repaint
    }

    /// Renders hover underline feedback and the floating Wikipedia / Master-Detail card.
    pub(super) fn render_preview_into(
        preview: &mut ClientPreviewState,
        preview_cfg: PreviewConfig,
        palette: &Palette,
        frame: &mut FrameData,
        pane_surface: Rect,
        occlusion: &mut crate::kitty_graphics::surface::Occlusion,
    ) {
        if !preview.is_visible() {
            return;
        }
        let Some(mut composed) = frame.to_ratatui_buffer() else {
            return;
        };

        if let Some(hover) = preview.hover.as_ref() {
            paint_reference_spans(
                &mut composed,
                hover.inner_rect,
                &hover.reference.spans,
                palette.accent,
                occlusion,
            );
        }

        if let Some(card) = preview.card.as_mut() {
            paint_reference_spans(
                &mut composed,
                card.anchor_pane_rect,
                &card.anchor_spans,
                palette.accent,
                occlusion,
            );
            render_preview_card(
                &mut composed,
                pane_surface,
                card,
                &preview_cfg,
                palette,
                occlusion,
            );
        }

        let cursor = if preview
            .card
            .as_ref()
            .is_some_and(PreviewCardState::has_keyboard_focus)
        {
            None
        } else {
            frame.cursor.clone()
        };
        frame.replace_from_ratatui_buffer_preserving_effects(&composed, cursor);
    }
}

fn target_key(target: &PreviewTarget) -> String {
    match target {
        PreviewTarget::File { path, .. } => path.display().to_string(),
        PreviewTarget::Url(url) => url.clone(),
    }
}

fn find_entry_index(entries: &[PreviewListEntry], target: &PreviewTarget) -> usize {
    let key = target_key(target);
    entries
        .iter()
        .position(|e| target_key(&e.location.target) == key)
        .unwrap_or(0)
}

fn tray_item_to_location(item: &crate::preview::PreviewTrayItem) -> PreviewLocation {
    PreviewLocation {
        target: PreviewTarget::File {
            path: PathBuf::from(&item.path),
            line: item.line,
            end_line: item.end_line,
        },
        title: item.title.clone(),
        note: item.note.clone(),
    }
}

fn max_card_scroll_y(card: &PreviewCardState) -> usize {
    let visible = usize::from(card.hits.viewer_area.height.max(1));
    let total = visual_line_count(&card.doc, card.hits.viewer_area.width.saturating_sub(2).max(12));
    total.saturating_sub(visible)
}

fn scroll_card_vertical(card: &mut PreviewCardState, delta: isize) {
    let max_y = max_card_scroll_y(card);
    if delta < 0 {
        card.scroll_y = card.scroll_y.saturating_sub(delta.unsigned_abs());
    } else {
        card.scroll_y = (card.scroll_y.saturating_add(delta as usize)).min(max_y);
    }
}

fn cycle_card_link(card: &mut PreviewCardState, delta: isize) {
    let count = card.doc.links.len();
    if count == 0 {
        card.selected_link = None;
        return;
    }
    let next = match card.selected_link {
        Some(cur) => (cur as isize + delta).rem_euclid(count as isize) as usize,
        None => 0,
    };
    card.selected_link = Some(next);
    let line_idx = card.doc.links[next].line_idx;
    let visible = usize::from(card.hits.viewer_area.height.max(1));
    if line_idx < card.scroll_y {
        card.scroll_y = line_idx;
    } else if line_idx >= card.scroll_y + visible {
        card.scroll_y = line_idx.saturating_sub(visible.saturating_sub(1));
    }
}

fn paint_reference_spans(
    buffer: &mut Buffer,
    inner_rect: Rect,
    spans: &[ReferenceSpan],
    accent: Color,
    occlusion: &mut crate::kitty_graphics::surface::Occlusion,
) {
    for span in spans {
        let y = inner_rect.y.saturating_add(span.row);
        if y >= buffer.area.bottom() {
            continue;
        }
        let x0 = inner_rect.x.saturating_add(span.start_col);
        let x1 = inner_rect
            .x
            .saturating_add(span.end_col)
            .min(buffer.area.right().saturating_sub(1));
        if x0 > x1 {
            continue;
        }
        occlusion.cover(Rect::new(x0, y, x1 - x0 + 1, 1));
        for x in x0..=x1 {
            let cell = &mut buffer[(x, y)];
            cell.set_style(
                cell.style()
                    .fg(accent)
                    .add_modifier(Modifier::UNDERLINED),
            );
        }
    }
}

fn compute_card_rect(pane_surface: Rect, card: &PreviewCardState, cfg: &PreviewConfig) -> Rect {
    if pane_surface.width < 16 || pane_surface.height < 6 {
        return pane_surface;
    }

    let (target_w, target_h) = if card.expanded {
        (
            pane_surface.width.saturating_sub(4).max(MIN_CARD_WIDTH),
            pane_surface.height.saturating_sub(2).max(MIN_CARD_HEIGHT),
        )
    } else if card.show_sidebar {
        // Master-Detail inspector gets generous width so both list and preview breathe.
        let w = (pane_surface.width * 82 / 100)
            .max(cfg.max_width)
            .min(pane_surface.width.saturating_sub(2));
        let h = (pane_surface.height * 78 / 100)
            .max(cfg.max_height)
            .min(pane_surface.height.saturating_sub(2));
        (w.max(MIN_CARD_WIDTH), h.max(MIN_CARD_HEIGHT))
    } else {
        let w = cfg
            .max_width
            .max(MIN_CARD_WIDTH)
            .min(pane_surface.width.saturating_sub(2));
        let h = cfg
            .max_height
            .max(MIN_CARD_HEIGHT)
            .min(pane_surface.height.saturating_sub(2));
        (w, h)
    };

    let width = target_w.min(pane_surface.width);
    let height = target_h.min(pane_surface.height);

    let (x, y) = if let Some((mx, my)) = card.manual_pos {
        let clamped_x = mx
            .max(pane_surface.x)
            .min(pane_surface.right().saturating_sub(width));
        let clamped_y = my
            .max(pane_surface.y)
            .min(pane_surface.bottom().saturating_sub(height));
        (clamped_x, clamped_y)
    } else if card.expanded || card.show_sidebar {
        let cx = pane_surface.x + pane_surface.width.saturating_sub(width) / 2;
        let cy = pane_surface.y + pane_surface.height.saturating_sub(height) / 2;
        (cx, cy)
    } else {
        let (ax, ay) = card.anchor_screen;
        let space_below = pane_surface.bottom().saturating_sub(ay.saturating_add(1));
        let space_above = ay.saturating_sub(pane_surface.y);

        let y = if space_below >= height {
            ay.saturating_add(1)
        } else if space_above >= height {
            ay.saturating_sub(height)
        } else if space_below >= space_above {
            pane_surface.bottom().saturating_sub(height)
        } else {
            pane_surface.y
        };
        let ideal_x = ax.saturating_sub(width / 4);
        let x = ideal_x
            .max(pane_surface.x)
            .min(pane_surface.right().saturating_sub(width));
        (x, y)
    };

    Rect::new(x, y, width, height).intersection(pane_surface)
}

#[derive(Clone)]
struct VisualRow {
    highlighted: bool,
    runs: Vec<(String, PreviewTokenStyle, Option<usize>)>,
}

fn should_soft_wrap(kind: PreviewKind) -> bool {
    matches!(kind, PreviewKind::Markdown | PreviewKind::Text | PreviewKind::Error | PreviewKind::Url)
}

fn visual_line_count(doc: &PreviewDocument, width: u16) -> usize {
    if !should_soft_wrap(doc.kind) || width < 8 {
        return doc.lines.len();
    }
    build_wrapped_rows(doc, width).len()
}

fn build_wrapped_rows(doc: &PreviewDocument, max_width: u16) -> Vec<VisualRow> {
    let max_w = usize::from(max_width.max(8));
    let mut rows = Vec::with_capacity(doc.lines.len());

    for line in &doc.lines {
        if !should_soft_wrap(doc.kind) {
            rows.push(VisualRow {
                highlighted: line.highlighted,
                runs: line
                    .spans
                    .iter()
                    .map(|s| (s.text.clone(), s.style, s.link_index))
                    .collect(),
            });
            continue;
        }

        let mut cur_runs: Vec<(String, PreviewTokenStyle, Option<usize>)> = Vec::new();
        let mut cur_w = 0usize;

        for span in &line.spans {
            if span.text.is_empty() {
                continue;
            }
            let mut chunk = String::new();
            for ch in span.text.chars() {
                let cw = ch.width().unwrap_or(1);
                if cur_w + cw > max_w && (cur_w > 0 || !chunk.is_empty()) {
                    if !chunk.is_empty() {
                        cur_runs.push((std::mem::take(&mut chunk), span.style, span.link_index));
                    }
                    rows.push(VisualRow {
                        highlighted: line.highlighted,
                        runs: std::mem::take(&mut cur_runs),
                    });
                    cur_w = 0;
                    if ch == ' ' {
                        continue;
                    }
                }
                chunk.push(ch);
                cur_w += cw;
            }
            if !chunk.is_empty() {
                cur_runs.push((chunk, span.style, span.link_index));
            }
        }
        rows.push(VisualRow {
            highlighted: line.highlighted,
            runs: cur_runs,
        });
    }
    rows
}

fn render_preview_card(
    buffer: &mut Buffer,
    pane_surface: Rect,
    card: &mut PreviewCardState,
    cfg: &PreviewConfig,
    palette: &Palette,
    occlusion: &mut crate::kitty_graphics::surface::Occlusion,
) {
    let outer = compute_card_rect(pane_surface, card, cfg);
    if outer.width < 12 || outer.height < 6 {
        return;
    }
    occlusion.cover(outer);

    let panel_bg = match palette.panel_bg {
        Color::Reset => palette.surface_dim,
        c => c,
    };
    let border_color = if card.has_keyboard_focus() || card.pinned {
        palette.accent
    } else {
        palette.surface1
    };

    Clear.render(outer, buffer);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(border_color).bg(panel_bg))
        .style(Style::default().bg(panel_bg).fg(palette.text));
    block.render(outer, buffer);

    // Top border header with strict 1-cell-wide monospace glyphs (zero alignment drift).
    let header_y = outer.y;
    let can_back = card.history_idx > 0;
    let can_fwd = card.history_idx + 1 < card.history.len();

    let mut rx = outer.right().saturating_sub(1);
    let place_btn = |rx: &mut u16, label: &str, active: bool, buf: &mut Buffer| -> Rect {
        let w = label.width() as u16;
        if *rx <= outer.x + w + 2 {
            return Rect::default();
        }
        *rx = rx.saturating_sub(w);
        let rect = Rect::new(*rx, header_y, w, 1);
        let style = if active {
            Style::default()
                .fg(palette.accent)
                .bg(panel_bg)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(palette.overlay0).bg(panel_bg)
        };
        buf.set_stringn(rect.x, rect.y, label, usize::from(w), style);
        rect
    };

    let btn_close = place_btn(&mut rx, " × ", true, buffer);
    let btn_expand = place_btn(
        &mut rx,
        if card.expanded { " ◱ " } else { " ⤢ " },
        card.expanded,
        buffer,
    );
    let btn_pin = place_btn(
        &mut rx,
        if card.pinned { " ● " } else { " ○ " },
        card.pinned,
        buffer,
    );
    let btn_forward = place_btn(&mut rx, " → ", can_fwd, buffer);
    let btn_back = place_btn(&mut rx, " ← ", can_back, buffer);
    let btn_sidebar = if !card.entries.is_empty() {
        place_btn(&mut rx, " ☰ ", card.show_sidebar, buffer)
    } else {
        Rect::default()
    };

    let title_x = outer.x.saturating_add(2);
    let title_max_w = rx.saturating_sub(title_x).saturating_sub(1);
    let loc_title = card
        .history
        .get(card.history_idx)
        .map(PreviewLocation::display_title)
        .unwrap_or_else(|| "Preview".into());
    let badge = card.doc.kind.badge();
    let header_text = format!(" [{badge}] {loc_title} ");
    buffer.set_stringn(
        title_x,
        header_y,
        &header_text,
        usize::from(title_max_w),
        Style::default()
            .fg(palette.text)
            .bg(panel_bg)
            .add_modifier(Modifier::BOLD),
    );
    let title_bar = Rect::new(outer.x, header_y, rx.saturating_sub(outer.x), 1);

    let inner = Rect::new(
        outer.x + 1,
        outer.y + 1,
        outer.width.saturating_sub(2),
        outer.height.saturating_sub(2),
    );

    // Optional Master-Detail sidebar column on the left.
    let show_list = card.show_sidebar && !card.entries.is_empty() && inner.width >= 44;
    let mut list_rows = Vec::new();
    let (list_area, viewer_outer) = if show_list {
        let list_w = (inner.width / 3).clamp(20, 30);
        let la = Rect::new(inner.x, inner.y, list_w, inner.height);
        let div_x = la.right();
        for y in inner.top()..inner.bottom() {
            buffer[(div_x, y)]
                .set_symbol("│")
                .set_style(Style::default().fg(palette.surface1).bg(panel_bg));
        }
        let vo = Rect::new(
            div_x + 1,
            inner.y,
            inner.right().saturating_sub(div_x + 1),
            inner.height,
        );
        (la, vo)
    } else {
        (Rect::default(), inner)
    };

    if show_list {
        let filtered = card.filtered_indices();
        let mut ly = list_area.y;

        // Top row of sidebar: filter box or concise counter.
        if ly < list_area.bottom() {
            let top_text = if card.focus == PreviewFocus::Filter {
                format!(" /{}▌", card.filter_query)
            } else if !card.filter_query.is_empty() {
                format!(" /{} ({})", card.filter_query, filtered.len())
            } else {
                format!(" Files ({})  [/]", filtered.len())
            };
            let top_style = if card.focus == PreviewFocus::Filter {
                Style::default()
                    .fg(palette.accent)
                    .bg(palette.surface0)
                    .add_modifier(Modifier::BOLD)
            } else if card.focus == PreviewFocus::List {
                Style::default()
                    .fg(palette.accent)
                    .bg(panel_bg)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette.overlay0).bg(panel_bg)
            };
            for x in list_area.left()..list_area.right() {
                buffer[(x, ly)].set_symbol(" ").set_style(top_style);
            }
            buffer.set_stringn(
                list_area.x,
                ly,
                &top_text,
                usize::from(list_area.width),
                top_style,
            );
            ly = ly.saturating_add(1);
        }

        let visible_rows = usize::from(list_area.bottom().saturating_sub(ly));
        if visible_rows > 0 {
            let sel_pos = filtered
                .iter()
                .position(|&idx| idx == card.selected_entry)
                .unwrap_or(0);
            if sel_pos < card.list_scroll {
                card.list_scroll = sel_pos;
            } else if sel_pos >= card.list_scroll + visible_rows {
                card.list_scroll = sel_pos.saturating_sub(visible_rows - 1);
            }

            for (row_offset, &entry_idx) in filtered
                .iter()
                .skip(card.list_scroll)
                .take(visible_rows)
                .enumerate()
            {
                let y = ly + row_offset as u16;
                let entry = &card.entries[entry_idx];
                let selected = entry_idx == card.selected_entry;
                let row_style = if selected && card.focus == PreviewFocus::List {
                    Style::default()
                        .fg(Color::Rgb(17, 17, 27))
                        .bg(palette.accent)
                        .add_modifier(Modifier::BOLD)
                } else if selected {
                    Style::default()
                        .fg(palette.text)
                        .bg(palette.active_row_bg)
                        .add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(palette.text).bg(panel_bg)
                };
                for x in list_area.left()..list_area.right() {
                    buffer[(x, y)].set_symbol(" ").set_style(row_style);
                }
                let glyph = if entry.from_tray {
                    "★"
                } else if entry
                    .location
                    .target
                    .path()
                    .is_some_and(is_image_extension)
                {
                    "◈"
                } else if entry
                    .location
                    .target
                    .path()
                    .is_some_and(Path::is_dir)
                {
                    "▸"
                } else {
                    "·"
                };
                let prefix = if selected { "›" } else { " " };
                let row_text = format!("{prefix}{glyph} {}", entry.label);
                buffer.set_stringn(
                    list_area.x,
                    y,
                    &row_text,
                    usize::from(list_area.width),
                    row_style,
                );
                list_rows.push((Rect::new(list_area.x, y, list_area.width, 1), entry_idx));
            }
        }
    }

    // Viewer column: subtitle bar (1 row) + content body.
    let mut vy = viewer_outer.y;
    if vy < viewer_outer.bottom() && viewer_outer.width > 2 {
        let note = card
            .history
            .get(card.history_idx)
            .and_then(|l| l.note.as_deref());
        let subtitle = if let Some(n) = note {
            format!(" {n} · {}", card.doc.subtitle)
        } else {
            format!(" {}", card.doc.subtitle)
        };
        buffer.set_stringn(
            viewer_outer.x,
            vy,
            &subtitle,
            usize::from(viewer_outer.width),
            Style::default().fg(palette.overlay0).bg(panel_bg),
        );
        vy = vy.saturating_add(1);
    }

    let body = Rect::new(
        viewer_outer.x,
        vy,
        viewer_outer.width,
        viewer_outer.bottom().saturating_sub(vy),
    );
    let mut link_hits = Vec::new();
    let mut total_visual_rows = card.doc.lines.len();

    if card.doc.kind == PreviewKind::Image {
        if let Some(img) = card.doc.image.as_ref() {
            let backdrop = color_to_rgb(panel_bg);
            let grid = render_image_grid(
                img,
                body.width,
                body.height,
                card.image_zoom,
                card.image_pan_x,
                card.image_pan_y,
                card.image_mode,
                backdrop,
            );
            let grid_h = grid.len() as u16;
            let grid_w = grid.first().map_or(0, |r| r.len()) as u16;
            let ox = body.x + body.width.saturating_sub(grid_w) / 2;
            let oy = body.y + body.height.saturating_sub(grid_h) / 2;
            for (ry, row) in grid.iter().enumerate() {
                let y = oy + ry as u16;
                if y >= body.bottom() {
                    break;
                }
                for (cx, cell) in row.iter().enumerate() {
                    let x = ox + cx as u16;
                    if x >= body.right() {
                        break;
                    }
                    let mut buf_cell = [0u8; 4];
                    let sym = cell.ch.encode_utf8(&mut buf_cell);
                    buffer[(x, y)]
                        .set_symbol(sym)
                        .set_style(Style::default().fg(cell.fg).bg(cell.bg));
                }
            }
        }
    } else if body.width > 2 && body.height > 0 {
        let visible_rows = usize::from(body.height);
        let provisional_w = body.width.saturating_sub(2).max(8);
        let wrapped = build_wrapped_rows(&card.doc, provisional_w);
        total_visual_rows = wrapped.len();
        let has_scrollbar = total_visual_rows > visible_rows && body.width > 6;
        let text_width = if has_scrollbar {
            body.width.saturating_sub(2)
        } else {
            body.width.saturating_sub(1)
        };
        let text_x = body.x.saturating_add(1);

        let max_scroll = total_visual_rows.saturating_sub(visible_rows);
        if card.scroll_y > max_scroll {
            card.scroll_y = max_scroll;
        }

        for row_offset in 0..visible_rows {
            let line_idx = card.scroll_y + row_offset;
            let Some(vrow) = wrapped.get(line_idx) else {
                break;
            };
            let y = body.y + row_offset as u16;
            let row_bg = if vrow.highlighted {
                palette.selection_bg
            } else {
                panel_bg
            };
            if vrow.highlighted {
                for x in text_x..text_x + text_width {
                    buffer[(x, y)]
                        .set_symbol(" ")
                        .set_style(Style::default().bg(row_bg));
                }
            }

            let mut col_cursor: usize = 0;
            let skip = if should_soft_wrap(card.doc.kind) {
                0
            } else {
                card.scroll_x
            };
            for (text, style_kind, link_index) in &vrow.runs {
                let is_selected_link =
                    link_index.is_some() && *link_index == card.selected_link;
                let style = token_style(*style_kind, palette, row_bg, is_selected_link);
                let mut span_screen_start: Option<u16> = None;
                let mut span_screen_end: u16 = 0;

                for ch in text.chars() {
                    let ch_w = ch.width().unwrap_or(1);
                    if col_cursor + ch_w <= skip {
                        col_cursor += ch_w;
                        continue;
                    }
                    let screen_col = col_cursor.saturating_sub(skip);
                    if screen_col >= usize::from(text_width) {
                        break;
                    }
                    let x = text_x + screen_col as u16;
                    let mut tmp = [0u8; 4];
                    let s = ch.encode_utf8(&mut tmp);
                    buffer[(x, y)].set_symbol(s).set_style(style);
                    if span_screen_start.is_none() {
                        span_screen_start = Some(x);
                    }
                    span_screen_end = x.saturating_add(ch_w.max(1) as u16);
                    col_cursor += ch_w;
                }

                if let (Some(link_idx), Some(sx)) = (*link_index, span_screen_start) {
                    let w = span_screen_end.saturating_sub(sx).max(1);
                    link_hits.push((Rect::new(sx, y, w, 1), link_idx));
                }
            }
        }

        if has_scrollbar {
            let sb_x = body.right().saturating_sub(1);
            let thumb_h = ((visible_rows as f32 / total_visual_rows as f32) * body.height as f32)
                .round()
                .clamp(1.0, body.height as f32) as u16;
            let track_span = body.height.saturating_sub(thumb_h);
            let thumb_y = if max_scroll == 0 {
                0
            } else {
                ((card.scroll_y as f32 / max_scroll as f32) * track_span as f32).round() as u16
            };
            for r in 0..body.height {
                let y = body.y + r;
                let is_thumb = r >= thumb_y && r < thumb_y + thumb_h;
                buffer[(sb_x, y)]
                    .set_symbol(if is_thumb { "┃" } else { "│" })
                    .set_style(
                        Style::default()
                            .fg(if is_thumb {
                                palette.accent
                            } else {
                                palette.surface1
                            })
                            .bg(panel_bg),
                    );
            }
        }
    }

    // Concise context-aware footer on bottom border.
    let footer_y = outer.bottom().saturating_sub(1);
    let footer_text = if card.focus == PreviewFocus::List {
        " ↑↓: browse · Enter/→: scroll view · /: filter · p: pin · z: expand · Esc ".to_owned()
    } else if card.focus == PreviewFocus::Filter {
        " type to filter · Enter: select · Esc: clear ".to_owned()
    } else if card.doc.kind == PreviewKind::Image {
        format!(
            " zoom {:.0}% (+/-/0) · arrows: pan · m: {} · s: files · p: pin · Esc ",
            card.image_zoom * 100.0,
            card.image_mode.label(),
        )
    } else {
        let max_y = total_visual_rows.saturating_sub(usize::from(body.height.max(1)));
        let pct = if max_y == 0 {
            100
        } else {
            ((card.scroll_y * 100) / max_y).min(100)
        };
        let link_hint = if card.doc.links.is_empty() {
            ""
        } else {
            " · Tab/Enter: follow"
        };
        format!(
            " {pct}% · ↑↓/wheel: scroll{link_hint} · Backspace: back · s: files · p: pin · Esc "
        )
    };
    let footer_max_w = outer.width.saturating_sub(4);
    buffer.set_stringn(
        outer.x.saturating_add(2),
        footer_y,
        &footer_text,
        usize::from(footer_max_w),
        Style::default().fg(palette.overlay0).bg(panel_bg),
    );

    card.hits = PreviewCardHits {
        outer,
        list_area,
        viewer_area: body,
        title_bar,
        btn_sidebar,
        btn_back,
        btn_forward,
        btn_pin,
        btn_expand,
        btn_close,
        list_rows,
        link_hits,
    };
}

fn token_style(
    kind: PreviewTokenStyle,
    palette: &Palette,
    bg: Color,
    selected_link: bool,
) -> Style {
    if selected_link {
        return Style::default()
            .fg(Color::Rgb(17, 17, 27))
            .bg(palette.accent)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED);
    }
    match kind {
        PreviewTokenStyle::Normal => Style::default().fg(palette.text).bg(bg),
        PreviewTokenStyle::Muted | PreviewTokenStyle::LineNumber | PreviewTokenStyle::Comment => {
            Style::default().fg(palette.overlay0).bg(bg)
        }
        PreviewTokenStyle::Heading1 => Style::default()
            .fg(palette.accent)
            .bg(bg)
            .add_modifier(Modifier::BOLD | Modifier::UNDERLINED),
        PreviewTokenStyle::Heading2 => Style::default()
            .fg(palette.accent)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        PreviewTokenStyle::Heading3 | PreviewTokenStyle::Bold => {
            Style::default().fg(palette.text).bg(bg).add_modifier(Modifier::BOLD)
        }
        PreviewTokenStyle::CodeInline | PreviewTokenStyle::CodeBlock => {
            Style::default().fg(palette.green).bg(palette.surface_dim)
        }
        PreviewTokenStyle::Keyword => Style::default()
            .fg(palette.accent)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
        PreviewTokenStyle::StringLiteral | PreviewTokenStyle::DiffAdd => {
            Style::default().fg(palette.green).bg(bg)
        }
        PreviewTokenStyle::Number | PreviewTokenStyle::DiffHunk => {
            Style::default().fg(palette.yellow).bg(bg)
        }
        PreviewTokenStyle::DiffRemove | PreviewTokenStyle::Error => {
            Style::default().fg(palette.red).bg(bg)
        }
        PreviewTokenStyle::Link => Style::default()
            .fg(palette.accent)
            .bg(bg)
            .add_modifier(Modifier::UNDERLINED),
        PreviewTokenStyle::DirectoryEntry => Style::default()
            .fg(palette.accent)
            .bg(bg)
            .add_modifier(Modifier::BOLD),
    }
}

fn color_to_rgb(color: Color) -> [u8; 3] {
    match color {
        Color::Rgb(r, g, b) => [r, g, b],
        _ => [24, 24, 37],
    }
}
