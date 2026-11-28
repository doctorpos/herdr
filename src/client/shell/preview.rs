//! Wikipedia-style floating preview card controller, hit-testing, keyboard hint
//! picker, mouse hysteresis, and ratatui renderer for `ClientShellState`.

use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime};

use crossterm::event::{KeyCode, KeyModifiers, MouseButton, MouseEvent, MouseEventKind};
use ratatui::buffer::Buffer;
use ratatui::layout::Rect;
use ratatui::style::{Color, Modifier, Style};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Widget};
use unicode_width::UnicodeWidthStr;

use super::*;
use crate::config::{PreviewConfig, PreviewImageModeConfig, PreviewTriggerConfig};
use crate::preview::{
    detect_reference_at, load_tray, render_image_grid, resolve_tray_dir, scan_pane_references,
    tray_mtime, ImageRenderMode, PaneReference, PreviewCache, PreviewDocument, PreviewKind,
    PreviewLocation, PreviewTarget, PreviewTokenStyle, PreviewTray, ReferenceSpan,
};

const HINT_CHARS: &[char] = &[
    'a', 's', 'd', 'f', 'g', 'h', 'j', 'k', 'l', 'q', 'w', 'e', 'r', 't', 'y', 'u', 'i', 'o',
    'p', 'z', 'x', 'c', 'v', 'b', 'n', 'm',
];

const TRAY_POLL_INTERVAL: Duration = Duration::from_millis(250);
const MIN_CARD_WIDTH: u16 = 34;
const MIN_CARD_HEIGHT: u16 = 10;

#[derive(Clone, Debug)]
struct HoverCandidate {
    pane_id: String,
    inner_rect: Rect,
    reference: PaneReference,
    open_at: Instant,
}

#[derive(Clone, Debug)]
pub(super) struct PreviewHintItem {
    pub(super) key: char,
    pub(super) reference: PaneReference,
}

#[derive(Clone, Debug)]
pub(super) struct PreviewHintMode {
    pub(super) pane_id: String,
    pub(super) inner_rect: Rect,
    pub(super) items: Vec<PreviewHintItem>,
    pub(super) tray: PreviewTray,
}

#[derive(Clone, Debug, Default)]
pub(super) struct PreviewCardHits {
    pub(super) outer: Rect,
    pub(super) inner: Rect,
    pub(super) title_bar: Rect,
    pub(super) btn_back: Rect,
    pub(super) btn_forward: Rect,
    pub(super) btn_pin: Rect,
    pub(super) btn_expand: Rect,
    pub(super) btn_close: Rect,
    pub(super) tray_tabs: Vec<(Rect, usize)>,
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
    pub(super) history: Vec<PreviewLocation>,
    pub(super) history_idx: usize,
    pub(super) doc: PreviewDocument,
    pub(super) scroll_y: usize,
    pub(super) scroll_x: usize,
    pub(super) selected_link: Option<usize>,
    pub(super) pinned: bool,
    pub(super) focused: bool,
    pub(super) expanded: bool,
    pub(super) manual_pos: Option<(u16, u16)>,
    pub(super) close_deadline: Option<Instant>,
    pub(super) image_zoom: f32,
    pub(super) image_pan_x: f32,
    pub(super) image_pan_y: f32,
    pub(super) image_mode: ImageRenderMode,
    pub(super) tray: PreviewTray,
    pub(super) active_tray_idx: Option<usize>,
    pub(super) hits: PreviewCardHits,
    drag: Option<PreviewDrag>,
}

#[derive(Default)]
pub(super) struct ClientPreviewState {
    hover: Option<HoverCandidate>,
    pub(super) hints: Option<PreviewHintMode>,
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
            || self.hints.is_some()
            || self.hover.as_ref().is_some_and(|h| !h.reference.spans.is_empty())
    }

    pub(super) fn blocks_fast_patch(&self) -> bool {
        self.card.is_some() || self.hints.is_some() || self.hover.is_some()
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
        self.hints = None;
        self.card = None;
        had
    }

    pub(super) fn clear_transient(&mut self) -> bool {
        let mut changed = false;
        if self.hover.take().is_some() {
            changed = true;
        }
        if self.hints.take().is_some() {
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

    /// Opens the keyboard preview picker (hint overlay on visible pane references +
    /// agent tray entries), or focuses/toggles the card if already open.
    pub(super) fn toggle_preview_picker(&mut self) -> bool {
        if !self.config.preview.enabled {
            return false;
        }
        if self.preview.hints.take().is_some() {
            return true;
        }
        if let Some(card) = self.preview.card.as_mut() {
            if card.focused {
                if !card.pinned {
                    self.preview.card = None;
                } else {
                    card.focused = false;
                }
            } else {
                card.focused = true;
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
        let tray = load_tray(&resolve_tray_dir(), &pane_id);
        let cwd = self.pane_cwd(&pane_id);
        let refs = self
            .pane_surface
            .as_ref()
            .and_then(|surface| {
                let pane = surface.panes.iter().find(|p| p.pane_id == pane_id)?;
                Some(scan_pane_references(
                    &surface.frame,
                    pane.inner_rect,
                    cwd.as_deref(),
                    HINT_CHARS.len(),
                ))
            })
            .unwrap_or_default();

        // If there are no detected paths in the pane, open the latest tray item directly.
        if refs.is_empty() {
            if let Some(item) = tray.items.get(tray.active_index).or_else(|| tray.items.last()) {
                let loc = tray_item_to_location(item);
                let anchor = (
                    hit.inner_rect.x.saturating_add(hit.inner_rect.width / 2),
                    hit.inner_rect.y.saturating_add(2),
                );
                self.open_preview_card(
                    pane_id,
                    anchor,
                    Vec::new(),
                    hit.inner_rect,
                    loc,
                    true,
                    true,
                    tray.clone(),
                    Some(tray.active_index.min(tray.items.len().saturating_sub(1))),
                );
                return true;
            }
            self.set_endpoint_error("no previewable files or images found in the active pane");
            return true;
        }

        // If there is exactly one reference and no tray items, open it right away!
        if refs.len() == 1 && tray.items.is_empty() {
            let reference = refs.into_iter().next().unwrap();
            let (ac, ar) = reference.anchor_cell();
            let anchor = (
                hit.inner_rect.x.saturating_add(ac),
                hit.inner_rect.y.saturating_add(ar),
            );
            let loc = PreviewLocation {
                target: reference.target,
                title: None,
                note: None,
            };
            self.open_preview_card(
                pane_id,
                anchor,
                reference.spans,
                hit.inner_rect,
                loc,
                false,
                true,
                tray,
                None,
            );
            return true;
        }

        let items = refs
            .into_iter()
            .zip(HINT_CHARS.iter().copied())
            .map(|(reference, key)| PreviewHintItem { key, reference })
            .collect();
        self.preview.hover = None;
        self.preview.hints = Some(PreviewHintMode {
            pane_id,
            inner_rect: hit.inner_rect,
            items,
            tray,
        });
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
        pinned: bool,
        focused: bool,
        tray: PreviewTray,
        active_tray_idx: Option<usize>,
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
        self.preview.hints = None;
        self.preview.card = Some(PreviewCardState {
            pane_id,
            anchor_screen,
            anchor_spans,
            anchor_pane_rect,
            history: vec![location],
            history_idx: 0,
            doc,
            scroll_y: initial_scroll,
            scroll_x: 0,
            selected_link,
            pinned,
            focused,
            expanded: false,
            manual_pos: None,
            close_deadline: None,
            image_zoom: 1.0,
            image_pan_x: 0.5,
            image_pan_y: 0.5,
            image_mode,
            tray,
            active_tray_idx,
            hits: PreviewCardHits::default(),
            drag: None,
        });
    }

    fn navigate_card_to(&mut self, location: PreviewLocation, tray_idx: Option<usize>) {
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
        card.active_tray_idx = tray_idx;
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

    fn select_tray_index(&mut self, idx: usize) -> bool {
        let item = self
            .preview
            .card
            .as_ref()
            .and_then(|c| c.tray.items.get(idx).cloned());
        let Some(item) = item else {
            return false;
        };
        self.navigate_card_to(tray_item_to_location(&item), Some(idx));
        true
    }

    /// Handles keyboard input when hint mode or a focused preview card is active.
    /// Returns `true` when the key was consumed by the preview UI.
    pub(super) fn handle_preview_key(
        &mut self,
        key: &crate::input::TerminalKey,
        outcome: &mut ClientShellInput,
    ) -> bool {
        // 1. Keyboard hint overlay (`a..z` for pane refs, `1..9` for agent tray items).
        if let Some(hints) = self.preview.hints.clone() {
            match key.code {
                KeyCode::Esc => {
                    self.preview.hints = None;
                    outcome.repaint = true;
                    return true;
                }
                KeyCode::Char(ch) if key.modifiers.is_empty() => {
                    let lower = ch.to_ascii_lowercase();
                    if let Some(digit) = lower.to_digit(10).filter(|&d| d >= 1 && d <= 9) {
                        let idx = (digit - 1) as usize;
                        if let Some(item) = hints.tray.items.get(idx) {
                            let anchor = (
                                hints.inner_rect.x.saturating_add(hints.inner_rect.width / 2),
                                hints.inner_rect.y.saturating_add(2),
                            );
                            self.open_preview_card(
                                hints.pane_id,
                                anchor,
                                Vec::new(),
                                hints.inner_rect,
                                tray_item_to_location(item),
                                true,
                                true,
                                hints.tray.clone(),
                                Some(idx),
                            );
                            outcome.repaint = true;
                            return true;
                        }
                    }
                    if let Some(found) = hints.items.iter().find(|item| item.key == lower) {
                        let (ac, ar) = found.reference.anchor_cell();
                        let anchor = (
                            hints.inner_rect.x.saturating_add(ac),
                            hints.inner_rect.y.saturating_add(ar),
                        );
                        let loc = PreviewLocation {
                            target: found.reference.target.clone(),
                            title: None,
                            note: None,
                        };
                        self.open_preview_card(
                            hints.pane_id,
                            anchor,
                            found.reference.spans.clone(),
                            hints.inner_rect,
                            loc,
                            false,
                            true,
                            hints.tray,
                            None,
                        );
                        outcome.repaint = true;
                        return true;
                    }
                    // Unmatched key cancels hint mode cleanly.
                    self.preview.hints = None;
                    outcome.repaint = true;
                    return true;
                }
                _ => {
                    self.preview.hints = None;
                    outcome.repaint = true;
                    return true;
                }
            }
        }

        // 2. Open preview card.
        let Some(focused) = self.preview.card.as_ref().map(|c| c.focused) else {
            return false;
        };

        if !focused {
            // Unfocused unpinned hover card dismisses on Esc or normal typing.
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

        let is_image = self
            .preview
            .card
            .as_ref()
            .is_some_and(|c| c.doc.kind == PreviewKind::Image);
        let page_step = self
            .preview
            .card
            .as_ref()
            .map(|c| usize::from(c.hits.inner.height.saturating_sub(2).max(4)))
            .unwrap_or(10);

        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Char('q'), KeyModifiers::NONE) => {
                self.preview.card = None;
                outcome.repaint = true;
                true
            }
            (KeyCode::Char('p'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    card.pinned = !card.pinned;
                    card.close_deadline = None;
                    if card.pinned {
                        // Keep focus so user can continue reading, or press Esc/click pane to type.
                    }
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
            // Image zoom & render mode toggles.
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
            // Scrolling / panning inside the floating block.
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
                    if is_image {
                        card.image_pan_x = (card.image_pan_x - 0.1).max(0.0);
                    } else {
                        card.scroll_x = card.scroll_x.saturating_sub(4);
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
                    let max_y = max_card_scroll_y(card);
                    card.scroll_y = max_y;
                }
                outcome.repaint = true;
                true
            }
            // Internal Wikipedia-style link cycling & activation.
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
                    self.navigate_card_to(loc, None);
                    outcome.repaint = true;
                }
                true
            }
            // History navigation (Back / Forward).
            (KeyCode::Backspace, _) | (KeyCode::Left, KeyModifiers::ALT) => {
                outcome.repaint |= self.navigate_card_history(-1);
                true
            }
            (KeyCode::Right, KeyModifiers::ALT) => {
                outcome.repaint |= self.navigate_card_history(1);
                true
            }
            // Tray tabs cycling with `,` / `.` (avoids `[`/`]` which Agus's keyboard lacks).
            (KeyCode::Char('.'), KeyModifiers::NONE) => {
                let next = self.preview.card.as_ref().and_then(|c| {
                    if c.tray.items.is_empty() {
                        return None;
                    }
                    let cur = c.active_tray_idx.unwrap_or(0);
                    Some((cur + 1) % c.tray.items.len())
                });
                if let Some(idx) = next {
                    outcome.repaint |= self.select_tray_index(idx);
                }
                true
            }
            (KeyCode::Char(','), KeyModifiers::NONE) => {
                let prev = self.preview.card.as_ref().and_then(|c| {
                    if c.tray.items.is_empty() {
                        return None;
                    }
                    let cur = c.active_tray_idx.unwrap_or(0);
                    Some((cur + c.tray.items.len() - 1) % c.tray.items.len())
                });
                if let Some(idx) = prev {
                    outcome.repaint |= self.select_tray_index(idx);
                }
                true
            }
            // Release keyboard focus back to chat while keeping pinned card visible.
            (KeyCode::Char('i'), KeyModifiers::NONE) => {
                if let Some(card) = self.preview.card.as_mut() {
                    if card.pinned {
                        card.focused = false;
                        outcome.repaint = true;
                    }
                }
                true
            }
            _ => true,
        }
    }

    /// Processes mouse events for the floating Wikipedia card (hover, bridge
    /// hysteresis, scroll inside card, dragging title bar, clicking links/buttons).
    /// Returns `true` when the mouse event was consumed by the card.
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

        // If dragging the preview card title bar, move it continuously.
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
                // Pointer entered the card: cancel any pending Wikipedia close timer!
                if let Some(card) = self.preview.card.as_mut() {
                    card.close_deadline = None;
                }
                match mouse.kind {
                    MouseEventKind::Moved => {
                        return true;
                    }
                    MouseEventKind::ScrollUp => {
                        if let Some(card) = self.preview.card.as_mut() {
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
                        }
                        outcome.repaint = true;
                        return true;
                    }
                    MouseEventKind::ScrollDown => {
                        if let Some(card) = self.preview.card.as_mut() {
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
                        }
                        outcome.repaint = true;
                        return true;
                    }
                    MouseEventKind::Down(MouseButton::Left) => {
                        if contains(card_hits.btn_close, point) {
                            self.preview.card = None;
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
                        if let Some((_, tab_idx)) = card_hits
                            .tray_tabs
                            .iter()
                            .find(|(rect, _)| contains(*rect, point))
                        {
                            outcome.repaint |= self.select_tray_index(*tab_idx);
                            return true;
                        }
                        if contains(card_hits.title_bar, point) {
                            if let Some(card) = self.preview.card.as_mut() {
                                card.pinned = true;
                                card.focused = true;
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
                                    card.focused = true;
                                }
                                self.navigate_card_to(loc, None);
                                outcome.repaint = true;
                            }
                            return true;
                        }
                        // Clicking body focuses the card for keyboard scrolling.
                        if let Some(card) = self.preview.card.as_mut() {
                            card.focused = true;
                        }
                        outcome.repaint = true;
                        return true;
                    }
                    MouseEventKind::Up(_) | MouseEventKind::Drag(_) => return true,
                    _ => return true,
                }
            } else {
                // Pointer is outside the open card.
                if mouse.kind == MouseEventKind::Down(MouseButton::Left) {
                    if let Some(card) = self.preview.card.as_mut() {
                        if card.pinned {
                            // Unfocus card so user can type/click in the chat beneath.
                            if card.focused {
                                card.focused = false;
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
                        if !card.pinned && !card.focused {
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
                let tray = load_tray(&resolve_tray_dir(), &pane_id);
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
                    false,
                    true,
                    tray,
                    None,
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

        // Don't start a new hover if a pinned/focused card is actively open.
        if self
            .preview
            .card
            .as_ref()
            .is_some_and(|c| c.pinned || c.focused)
        {
            return false;
        }

        // Fast-path: pointer still inside the currently pending hover reference.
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
            // If the open card is already displaying this exact target, keep it alive!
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
        let reference = detect_reference_at(&surface.frame, pane.inner_rect, cwd.as_deref(), col, row)?;
        Some((hit.pane_id.clone(), hit, reference))
    }

    /// Periodic timer hook: opens pending hover cards after `hover_delay_ms`,
    /// closes unpinned cards after bridge `close_delay_ms`, and watches the
    /// active pane's agent tray for `herdr preview open` pushes.
    pub(crate) fn tick_preview(&mut self, now: Instant) -> bool {
        if !self.config.preview.enabled {
            return self.preview.clear_all();
        }
        let mut repaint = false;

        // 1. Fire pending Wikipedia hover card when delay expires.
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
                    let tray = load_tray(&resolve_tray_dir(), &hover.pane_id);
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
                        false,
                        false,
                        tray,
                        None,
                    );
                    repaint = true;
                }
            }
        }

        // 2. Close unpinned card if pointer left both anchor and card past close_delay_ms.
        if self.preview.card.as_ref().is_some_and(|card| {
            !card.pinned
                && !card.focused
                && card.close_deadline.is_some_and(|deadline| now >= deadline)
        }) {
            self.preview.card = None;
            repaint = true;
        }

        // 3. Lightweight `stat` poll of the active pane's agent preview tray.
        let due = self
            .preview
            .last_tray_poll
            .is_none_or(|last| now.saturating_duration_since(last) >= TRAY_POLL_INTERVAL);
        if due && self.overlay.is_none() && self.mode == ClientShellMode::Terminal {
            self.preview.last_tray_poll = Some(now);
            if let Some(pane_id) = self.focused_pane_id() {
                let dir = resolve_tray_dir();
                let mtime = tray_mtime(&dir, &pane_id);
                let pane_changed = self.preview.observed_tray_pane.as_deref() != Some(pane_id.as_str());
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
                            let anchor = (
                                hit.inner_rect.x.saturating_add(hit.inner_rect.width / 2),
                                hit.inner_rect.y.saturating_add(1),
                            );
                            self.open_preview_card(
                                pane_id,
                                anchor,
                                Vec::new(),
                                hit.inner_rect,
                                tray_item_to_location(&item),
                                true,
                                false,
                                tray,
                                Some(idx),
                            );
                            repaint = true;
                        }
                    } else if let Some(card) = self.preview.card.as_mut() {
                        if card.pane_id == pane_id {
                            card.tray = tray;
                            repaint = true;
                        }
                    }
                }
            }
        }

        repaint
    }

    /// Renders hover underline feedback, keyboard hint badges, and the floating
    /// Wikipedia-style preview card onto the composed frame.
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

        // 1. Subtle underline on hovered path while waiting for hover delay.
        if let Some(hover) = preview.hover.as_ref() {
            paint_reference_spans(
                &mut composed,
                hover.inner_rect,
                &hover.reference.spans,
                palette.accent,
                occlusion,
            );
        }

        // 2. Keyboard hint badges (`[a]`, `[s]`, ... + top tray strip).
        if let Some(hints) = preview.hints.as_ref() {
            render_hint_overlay(&mut composed, hints, palette, occlusion);
        }

        // 3. Open floating Wikipedia preview card.
        if let Some(card) = preview.card.as_mut() {
            // Keep anchor highlighted subtly so user always sees what the card refers to.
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

        let cursor = if preview.card.as_ref().is_some_and(|c| c.focused) || preview.hints.is_some()
        {
            None
        } else {
            frame.cursor.clone()
        };
        frame.replace_from_ratatui_buffer_preserving_effects(&composed, cursor);
    }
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
    let visible = usize::from(card.hits.inner.height.max(1));
    card.doc.lines.len().saturating_sub(visible)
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
        Some(cur) => {
            let shifted = (cur as isize + delta).rem_euclid(count as isize);
            shifted as usize
        }
        None => 0,
    };
    card.selected_link = Some(next);
    // Keep the newly selected link visible inside the viewport.
    let line_idx = card.doc.links[next].line_idx;
    let visible = usize::from(card.hits.inner.height.max(1));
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

fn render_hint_overlay(
    buffer: &mut Buffer,
    hints: &PreviewHintMode,
    palette: &Palette,
    occlusion: &mut crate::kitty_graphics::surface::Occlusion,
) {
    let badge_style = Style::default()
        .fg(Color::Rgb(17, 17, 27))
        .bg(palette.accent)
        .add_modifier(Modifier::BOLD);

    for item in &hints.items {
        let (col, row) = item.reference.anchor_cell();
        let x = hints.inner_rect.x.saturating_add(col);
        let y = hints.inner_rect.y.saturating_add(row);
        if x >= buffer.area.right() || y >= buffer.area.bottom() {
            continue;
        }
        let label = format!(" {} ", item.key);
        let w = (label.len() as u16).min(buffer.area.right().saturating_sub(x));
        occlusion.cover(Rect::new(x, y, w, 1));
        buffer.set_stringn(x, y, &label, usize::from(w), badge_style);
    }

    // Top helper bar listing agent tray items (`1..9`) if present.
    let bar_y = hints.inner_rect.y;
    let bar_x = hints.inner_rect.x;
    let bar_w = hints.inner_rect.width;
    if bar_w > 12 && bar_y < buffer.area.bottom() {
        let mut msg = String::from(" Preview hints: press letter to open · Esc cancel");
        if !hints.tray.items.is_empty() {
            msg.push_str("  │  Agent tray: ");
            for (idx, item) in hints.tray.items.iter().take(9).enumerate() {
                let name = item.title.as_deref().unwrap_or_else(|| {
                    Path::new(&item.path)
                        .file_name()
                        .and_then(|s| s.to_str())
                        .unwrap_or(&item.path)
                });
                msg.push_str(&format!("[{}] {}  ", idx + 1, name));
            }
        }
        let bar_rect = Rect::new(bar_x, bar_y, bar_w, 1).intersection(buffer.area);
        occlusion.cover(bar_rect);
        let bar_style = Style::default()
            .fg(palette.text)
            .bg(palette.surface_dim)
            .add_modifier(Modifier::BOLD);
        for x in bar_rect.left()..bar_rect.right() {
            buffer[(x, bar_rect.y)].set_symbol(" ").set_style(bar_style);
        }
        buffer.set_stringn(bar_rect.x, bar_rect.y, &msg, usize::from(bar_rect.width), bar_style);
    }
}

fn compute_card_rect(
    pane_surface: Rect,
    card: &PreviewCardState,
    cfg: &PreviewConfig,
) -> Rect {
    if pane_surface.width < 16 || pane_surface.height < 6 {
        return pane_surface;
    }

    let (target_w, target_h) = if card.expanded {
        (
            pane_surface.width.saturating_sub(4).max(MIN_CARD_WIDTH),
            pane_surface.height.saturating_sub(2).max(MIN_CARD_HEIGHT),
        )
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
    } else if card.expanded {
        let cx = pane_surface.x + pane_surface.width.saturating_sub(width) / 2;
        let cy = pane_surface.y + pane_surface.height.saturating_sub(height) / 2;
        (cx, cy)
    } else {
        let (ax, ay) = card.anchor_screen;
        let space_below = pane_surface.bottom().saturating_sub(ay.saturating_add(1));
        let space_above = ay.saturating_sub(pane_surface.y);

        // Wikipedia-style placement: open below anchor if it fits, else above, never covering anchor line.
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
    let border_color = if card.focused || card.pinned {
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

    // Header row overlaid on top border (title + history + pin/expand/close buttons).
    let header_y = outer.y;
    let can_back = card.history_idx > 0;
    let can_fwd = card.history_idx + 1 < card.history.len();

    let btn_close_str = " × ";
    let btn_expand_str = if card.expanded { " ◱ " } else { " ⤢ " };
    let btn_pin_str = if card.pinned { " 📌 " } else { " ○ " };
    let btn_fwd_str = " → ";
    let btn_back_str = " ← ";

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

    let btn_close = place_btn(&mut rx, btn_close_str, true, buffer);
    let btn_expand = place_btn(&mut rx, btn_expand_str, card.expanded, buffer);
    let btn_pin = place_btn(&mut rx, btn_pin_str, card.pinned, buffer);
    let btn_forward = place_btn(&mut rx, btn_fwd_str, can_fwd, buffer);
    let btn_back = place_btn(&mut rx, btn_back_str, can_back, buffer);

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

    // Inner layout: optional tray strip (1 row) + subtitle (1 row) + body + footer border.
    let inner_full = Rect::new(
        outer.x + 1,
        outer.y + 1,
        outer.width.saturating_sub(2),
        outer.height.saturating_sub(2),
    );
    let mut cursor_y = inner_full.y;
    let mut tray_tabs = Vec::new();

    if card.tray.items.len() > 1 && cursor_y < inner_full.bottom() {
        let mut tx = inner_full.x;
        for (idx, item) in card.tray.items.iter().enumerate() {
            let name = item.title.as_deref().unwrap_or_else(|| {
                Path::new(&item.path)
                    .file_name()
                    .and_then(|s| s.to_str())
                    .unwrap_or(&item.path)
            });
            let short: String = name.chars().take(18).collect();
            let chip = format!(" {}/{} {} ", idx + 1, card.tray.items.len(), short);
            let w = chip.width() as u16;
            if tx.saturating_add(w) > inner_full.right() {
                break;
            }
            let active = card.active_tray_idx == Some(idx);
            let style = if active {
                Style::default()
                    .fg(Color::Rgb(17, 17, 27))
                    .bg(palette.accent)
                    .add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(palette.overlay0).bg(palette.surface_dim)
            };
            buffer.set_stringn(tx, cursor_y, &chip, usize::from(w), style);
            tray_tabs.push((Rect::new(tx, cursor_y, w, 1), idx));
            tx = tx.saturating_add(w + 1);
        }
        cursor_y = cursor_y.saturating_add(1);
    }

    // Subtitle / note bar (1 row).
    if cursor_y < inner_full.bottom() {
        let note = card
            .history
            .get(card.history_idx)
            .and_then(|l| l.note.as_deref());
        let subtitle = if let Some(n) = note {
            format!("{n} · {}", card.doc.subtitle)
        } else {
            card.doc.subtitle.clone()
        };
        buffer.set_stringn(
            inner_full.x,
            cursor_y,
            &subtitle,
            usize::from(inner_full.width),
            Style::default().fg(palette.overlay0).bg(panel_bg),
        );
        cursor_y = cursor_y.saturating_add(1);
    }

    let body = Rect::new(
        inner_full.x,
        cursor_y,
        inner_full.width,
        inner_full.bottom().saturating_sub(cursor_y),
    );
    let mut link_hits = Vec::new();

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
    } else {
        // Reserve 1 rightmost column for a visual scrollbar when content overflows.
        let total_lines = card.doc.lines.len();
        let visible_rows = usize::from(body.height);
        let has_scrollbar = total_lines > visible_rows && body.width > 6;
        let text_width = if has_scrollbar {
            body.width.saturating_sub(2)
        } else {
            body.width
        };

        let max_scroll = total_lines.saturating_sub(visible_rows);
        if card.scroll_y > max_scroll {
            card.scroll_y = max_scroll;
        }

        for row_offset in 0..visible_rows {
            let line_idx = card.scroll_y + row_offset;
            let Some(line) = card.doc.lines.get(line_idx) else {
                break;
            };
            let y = body.y + row_offset as u16;
            let row_bg = if line.highlighted {
                palette.selection_bg
            } else {
                panel_bg
            };
            if line.highlighted {
                for x in body.x..body.x + text_width {
                    buffer[(x, y)]
                        .set_symbol(" ")
                        .set_style(Style::default().bg(row_bg));
                }
            }

            let mut col_cursor: usize = 0;
            let skip = card.scroll_x;
            for span in &line.spans {
                let is_selected_link =
                    span.link_index.is_some() && span.link_index == card.selected_link;
                let style = token_style(span.style, palette, row_bg, is_selected_link);
                let mut span_screen_start: Option<u16> = None;
                let mut span_screen_end: u16 = 0;

                for ch in span.text.chars() {
                    let ch_w = unicode_width::UnicodeWidthChar::width(ch).unwrap_or(1);
                    if col_cursor + ch_w <= skip {
                        col_cursor += ch_w;
                        continue;
                    }
                    let screen_col = col_cursor.saturating_sub(skip);
                    if screen_col >= usize::from(text_width) {
                        break;
                    }
                    let x = body.x + screen_col as u16;
                    let mut tmp = [0u8; 4];
                    let s = ch.encode_utf8(&mut tmp);
                    buffer[(x, y)].set_symbol(s).set_style(style);
                    if span_screen_start.is_none() {
                        span_screen_start = Some(x);
                    }
                    span_screen_end = x.saturating_add(ch_w.max(1) as u16);
                    col_cursor += ch_w;
                }

                if let (Some(link_idx), Some(sx)) = (span.link_index, span_screen_start) {
                    let w = span_screen_end.saturating_sub(sx).max(1);
                    link_hits.push((Rect::new(sx, y, w, 1), link_idx));
                }
            }
        }

        // Draw compact scrollbar thumb.
        if has_scrollbar && body.height > 0 {
            let sb_x = body.right().saturating_sub(1);
            let thumb_h = ((visible_rows as f32 / total_lines as f32) * body.height as f32)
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
                buffer[(sb_x, y)].set_symbol(if is_thumb { "┃" } else { "│" }).set_style(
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

    // Bottom footer hints overlaid on bottom border (Tailored for keyboards without [ or PageUp).
    let footer_y = outer.bottom().saturating_sub(1);
    let footer_text = if card.doc.kind == PreviewKind::Image {
        format!(
            " zoom {:.0}% (+/-/0) · arrows: pan · m: {} · p: pin · z: expand · Esc ",
            card.image_zoom * 100.0,
            card.image_mode.label(),
        )
    } else {
        let pos_pct = if card.doc.lines.is_empty() {
            100
        } else {
            let max_y = card.doc.lines.len().saturating_sub(usize::from(body.height.max(1)));
            if max_y == 0 {
                100
            } else {
                ((card.scroll_y * 100) / max_y).min(100)
            }
        };
        let link_hint = if card.doc.links.is_empty() {
            ""
        } else {
            " · Tab/Enter: follow"
        };
        format!(
            " {pos_pct}% · ↑↓/wheel: scroll{link_hint} · Backspace: back · p: pin · z: expand · Esc "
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
        inner: body,
        title_bar,
        btn_back,
        btn_forward,
        btn_pin,
        btn_expand,
        btn_close,
        tray_tabs,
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
