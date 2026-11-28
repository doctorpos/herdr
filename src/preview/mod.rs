//! Client-side rich preview engine for Wikipedia-style floating cards.
//!
//! Pure data and filesystem loaders kept separate from terminal rendering so
//! reference detection, Markdown/code formatting, image rasterization, and
//! agent preview trays are independently unit-testable without PTYs.

pub(crate) mod content;
pub(crate) mod detect;
pub(crate) mod image_render;
pub(crate) mod tray;

pub(crate) use content::{
    PreviewCache, PreviewDocument, PreviewKind, PreviewTokenStyle,
};
pub(crate) use detect::{
    detect_reference_at, scan_pane_references, PaneReference, PreviewTarget, ReferenceSpan,
};
pub(crate) use image_render::{render_image_grid, ImageRenderMode};
pub(crate) use tray::{
    clear_tray, load_tray, push_tray_item, resolve_tray_dir, tray_mtime, PreviewTray,
    PreviewTrayItem,
};

/// Describes a navigable location inside the preview history stack.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewLocation {
    pub(crate) target: PreviewTarget,
    pub(crate) title: Option<String>,
    pub(crate) note: Option<String>,
}

impl PreviewLocation {
    pub(crate) fn display_title(&self) -> String {
        if let Some(title) = self.title.as_deref().filter(|t| !t.trim().is_empty()) {
            return title.to_owned();
        }
        match &self.target {
            PreviewTarget::File {
                path,
                line,
                end_line,
            } => {
                let name = path
                    .file_name()
                    .and_then(|s| s.to_str())
                    .map(str::to_owned)
                    .unwrap_or_else(|| path.display().to_string());
                match (line, end_line) {
                    (Some(start), Some(end)) if end > start => format!("{name}:{start}-{end}"),
                    (Some(start), _) => format!("{name}:{start}"),
                    _ => name,
                }
            }
            PreviewTarget::Url(url) => url.clone(),
        }
    }
}
