//! Extracts local file, directory, image, and hyperlink references from visible
//! pane cells without touching the PTY or blocking the render loop.

use std::path::{Path, PathBuf};

use crate::protocol::{FrameData, SurfaceRect};

/// A resolved destination that a preview card can display.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum PreviewTarget {
    File {
        path: PathBuf,
        line: Option<usize>,
        end_line: Option<usize>,
    },
    Url(String),
}

impl PreviewTarget {
    pub(crate) fn path(&self) -> Option<&Path> {
        match self {
            Self::File { path, .. } => Some(path.as_path()),
            Self::Url(_) => None,
        }
    }
}

/// One row-local cell range belonging to a detected reference.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct ReferenceSpan {
    pub(crate) row: u16,
    pub(crate) start_col: u16,
    pub(crate) end_col: u16,
}

impl ReferenceSpan {
    pub(crate) fn contains(self, col: u16, row: u16) -> bool {
        self.row == row && col >= self.start_col && col <= self.end_col
    }
}

/// A reference detected inside a pane's visible viewport.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PaneReference {
    pub(crate) target: PreviewTarget,
    pub(crate) label: String,
    pub(crate) spans: Vec<ReferenceSpan>,
}

impl PaneReference {
    pub(crate) fn contains(&self, col: u16, row: u16) -> bool {
        self.spans.iter().any(|span| span.contains(col, row))
    }

    pub(crate) fn anchor_cell(&self) -> (u16, u16) {
        self.spans
            .first()
            .map(|span| (span.start_col, span.row))
            .unwrap_or((0, 0))
    }
}

/// Resolves a single reference at pane-local `(col, row)`, checking explicit
/// OSC 8 hyperlinks first and then file paths in visible text.
pub(crate) fn detect_reference_at(
    frame: &FrameData,
    pane_rect: SurfaceRect,
    cwd: Option<&Path>,
    col: u16,
    row: u16,
) -> Option<PaneReference> {
    if col >= pane_rect.width || row >= pane_rect.height {
        return None;
    }

    if let Some(osc) = detect_osc8_at(frame, pane_rect, cwd, col, row) {
        return Some(osc);
    }

    let rows = extract_pane_rows(frame, pane_rect);
    let line = rows.get(usize::from(row))?;
    // First try single-line token matching on the exact row.
    for candidate in find_text_candidates(line, row) {
        if candidate.span.contains(col, row) {
            if let Some(target) = resolve_candidate_token(&candidate.token, cwd) {
                return Some(PaneReference {
                    target,
                    label: candidate.token,
                    spans: vec![candidate.span],
                });
            }
        }
    }

    // Fallback: wrapped paths spanning the current row and its immediate neighbor.
    if usize::from(row) + 1 < rows.len() {
        if let Some(wrapped) = detect_wrapped_pair(&rows, row, cwd) {
            if wrapped.contains(col, row) {
                return Some(wrapped);
            }
        }
    }
    if row > 0 {
        if let Some(wrapped) = detect_wrapped_pair(&rows, row - 1, cwd) {
            if wrapped.contains(col, row) {
                return Some(wrapped);
            }
        }
    }

    None
}

/// Scans all visible references in a pane (for keyboard hint mode).
///
/// Deduplicates overlapping spans so OSC 8 links win over plain-text matches.
pub(crate) fn scan_pane_references(
    frame: &FrameData,
    pane_rect: SurfaceRect,
    cwd: Option<&Path>,
    max_items: usize,
) -> Vec<PaneReference> {
    let mut results: Vec<PaneReference> = Vec::new();
    let rows = extract_pane_rows(frame, pane_rect);

    // 1. Collect explicit OSC 8 hyperlinks first.
    let mut visited_osc = vec![false; usize::from(pane_rect.width) * usize::from(pane_rect.height)];
    let width = usize::from(pane_rect.width);
    for r in 0..pane_rect.height {
        for c in 0..pane_rect.width {
            let idx = usize::from(r) * width + usize::from(c);
            if visited_osc[idx] {
                continue;
            }
            if let Some(reference) = detect_osc8_at(frame, pane_rect, cwd, c, r) {
                for span in &reference.spans {
                    for sc in span.start_col..=span.end_col {
                        let sidx = usize::from(span.row) * width + usize::from(sc);
                        if let Some(slot) = visited_osc.get_mut(sidx) {
                            *slot = true;
                        }
                    }
                }
                results.push(reference);
                if results.len() >= max_items {
                    return results;
                }
            }
        }
    }

    // 2. Scan text rows for file paths and line references.
    for (r_idx, line) in rows.iter().enumerate() {
        let row = r_idx as u16;
        for candidate in find_text_candidates(line, row) {
            let overlaps = results.iter().any(|existing| {
                existing.spans.iter().any(|s| {
                    s.row == candidate.span.row
                        && s.start_col <= candidate.span.end_col
                        && candidate.span.start_col <= s.end_col
                })
            });
            if overlaps {
                continue;
            }
            if let Some(target) = resolve_candidate_token(&candidate.token, cwd) {
                results.push(PaneReference {
                    target,
                    label: candidate.token,
                    spans: vec![candidate.span],
                });
                if results.len() >= max_items {
                    return results;
                }
            }
        }
    }

    // Sort bottom-to-top (most recent chat output first), then left-to-right,
    // and deduplicate identical canonical paths keeping the most recent occurrence.
    results.sort_by_key(|item| {
        let (col, row) = item.anchor_cell();
        (std::cmp::Reverse(row), col)
    });
    let mut seen_paths: std::collections::HashSet<String> = std::collections::HashSet::new();
    results.retain(|item| {
        let key = match &item.target {
            PreviewTarget::File { path, .. } => path.display().to_string(),
            PreviewTarget::Url(url) => url.clone(),
        };
        seen_paths.insert(key)
    });
    results.truncate(max_items);
    results
}

fn pane_cell(
    frame: &FrameData,
    pane_rect: SurfaceRect,
    col: u16,
    row: u16,
) -> Option<&crate::protocol::CellData> {
    let x = usize::from(pane_rect.x) + usize::from(col);
    let y = usize::from(pane_rect.y) + usize::from(row);
    if x >= usize::from(frame.width) || y >= usize::from(frame.height) {
        return None;
    }
    frame.cells.get(y * usize::from(frame.width) + x)
}

fn detect_osc8_at(
    frame: &FrameData,
    pane_rect: SurfaceRect,
    cwd: Option<&Path>,
    col: u16,
    row: u16,
) -> Option<PaneReference> {
    let hyperlink_id = pane_cell(frame, pane_rect, col, row)?.hyperlink?;
    let uri = frame.hyperlinks.get(hyperlink_id as usize)?;
    let target = resolve_uri(uri, cwd)?;

    let width = usize::from(pane_rect.width);
    let height = usize::from(pane_rect.height);
    if width == 0 || height == 0 {
        return None;
    }
    let center = usize::from(row) * width + usize::from(col);
    let matches_id = |index: usize| {
        pane_cell(frame, pane_rect, (index % width) as u16, (index / width) as u16)
            .and_then(|c| c.hyperlink)
            == Some(hyperlink_id)
    };
    let mut start = center;
    let mut end = center;
    let mut guard = 4096usize;
    while start > 0 && matches_id(start - 1) && guard > 0 {
        start -= 1;
        guard -= 1;
    }
    while end + 1 < width * height && matches_id(end + 1) && guard > 0 {
        end += 1;
        guard -= 1;
    }

    let mut label = String::new();
    let mut spans = Vec::new();
    for r in (start / width)..=(end / width) {
        let sc = if r == start / width { start % width } else { 0 };
        let ec = if r == end / width {
            end % width
        } else {
            width - 1
        };
        for c in sc..=ec {
            if let Some(cell) = pane_cell(frame, pane_rect, c as u16, r as u16) {
                label.push_str(&cell.symbol);
            }
        }
        spans.push(ReferenceSpan {
            row: r as u16,
            start_col: sc as u16,
            end_col: ec as u16,
        });
    }
    let label = label.trim().to_owned();
    let label = if label.is_empty() {
        uri.clone()
    } else {
        label
    };
    Some(PaneReference {
        target,
        label,
        spans,
    })
}

fn extract_pane_rows(frame: &FrameData, pane_rect: SurfaceRect) -> Vec<Vec<char>> {
    let mut rows = Vec::with_capacity(usize::from(pane_rect.height));
    for r in 0..pane_rect.height {
        let mut chars = Vec::with_capacity(usize::from(pane_rect.width));
        for c in 0..pane_rect.width {
            let ch = pane_cell(frame, pane_rect, c, r)
                .and_then(|cell| cell.symbol.chars().next())
                .unwrap_or(' ');
            chars.push(ch);
        }
        rows.push(chars);
    }
    rows
}

struct TextCandidate {
    token: String,
    span: ReferenceSpan,
}

fn find_text_candidates(row_chars: &[char], row: u16) -> Vec<TextCandidate> {
    let mut candidates = Vec::new();
    let len = row_chars.len();
    let mut i = 0;

    while i < len {
        while i < len && is_outer_delimiter(row_chars[i]) {
            i += 1;
        }
        if i >= len {
            break;
        }
        let start = i;
        while i < len && !is_outer_delimiter(row_chars[i]) {
            i += 1;
        }
        let end = i; // exclusive
        if end <= start {
            continue;
        }
        let raw: String = row_chars[start..end].iter().collect();

        // Handle Markdown link syntax `[label](target)` inside a single token or adjacent.
        if let Some((inner_start, inner_end, inner_token)) = extract_markdown_paren(&raw, start) {
            if looks_like_reference_token(&inner_token) {
                candidates.push(TextCandidate {
                    token: inner_token,
                    span: ReferenceSpan {
                        row,
                        start_col: inner_start as u16,
                        end_col: inner_end.saturating_sub(1) as u16,
                    },
                });
            }
        }

        let (trimmed, trim_start, trim_end) = trim_token_punctuation(&raw);
        if !trimmed.is_empty() && looks_like_reference_token(trimmed) {
            let s = start + trim_start;
            let e = end.saturating_sub(trim_end);
            if e > s {
                candidates.push(TextCandidate {
                    token: trimmed.to_owned(),
                    span: ReferenceSpan {
                        row,
                        start_col: s as u16,
                        end_col: (e - 1) as u16,
                    },
                });
            }
        }
    }

    candidates
}

fn detect_wrapped_pair(
    rows: &[Vec<char>],
    top_row: u16,
    cwd: Option<&Path>,
) -> Option<PaneReference> {
    let top = rows.get(usize::from(top_row))?;
    let bottom = rows.get(usize::from(top_row) + 1)?;
    if top.is_empty() || bottom.is_empty() {
        return None;
    }
    // Only join when the top row ends with a non-whitespace path character.
    if is_outer_delimiter(*top.last()?) {
        return None;
    }
    let mut top_start = top.len();
    while top_start > 0 && !is_outer_delimiter(top[top_start - 1]) {
        top_start -= 1;
    }
    let mut bottom_end = 0;
    while bottom_end < bottom.len() && !is_outer_delimiter(bottom[bottom_end]) {
        bottom_end += 1;
    }
    if bottom_end == 0 {
        return None;
    }

    let mut joined = String::with_capacity((top.len() - top_start) + bottom_end);
    for &ch in &top[top_start..] {
        joined.push(ch);
    }
    for &ch in &bottom[..bottom_end] {
        joined.push(ch);
    }
    let (trimmed, trim_left, trim_right) = trim_token_punctuation(&joined);
    if !looks_like_reference_token(trimmed) {
        return None;
    }
    let target = resolve_candidate_token(trimmed, cwd)?;
    let top_len = top.len() - top_start;
    let span_top_start = top_start + trim_left.min(top_len.saturating_sub(1));
    let span_bottom_end = bottom_end.saturating_sub(trim_right).max(1);
    Some(PaneReference {
        target,
        label: trimmed.to_owned(),
        spans: vec![
            ReferenceSpan {
                row: top_row,
                start_col: span_top_start as u16,
                end_col: (top.len() - 1) as u16,
            },
            ReferenceSpan {
                row: top_row + 1,
                start_col: 0,
                end_col: (span_bottom_end - 1) as u16,
            },
        ],
    })
}

fn is_outer_delimiter(ch: char) -> bool {
    ch.is_whitespace()
        || matches!(
            ch,
            '"' | '\''
                | '`'
                | '<'
                | '>'
                | '│'
                | '┃'
                | '─'
                | '┌'
                | '┐'
                | '└'
                | '┘'
                | '├'
                | '┤'
                | '┬'
                | '┴'
                | '┼'
                | '╭'
                | '╮'
                | '╰'
                | '╯'
                | '«'
                | '»'
        )
}

fn trim_token_punctuation(raw: &str) -> (&str, usize, usize) {
    let chars: Vec<(usize, char)> = raw.char_indices().collect();
    let mut left_idx = 0;
    let mut right_idx = chars.len();

    while left_idx < right_idx
        && matches!(
            chars[left_idx].1,
            '(' | '[' | '{' | ',' | ';' | '*' | '_' | '"' | '\'' | '`'
        )
    {
        left_idx += 1;
    }
    while right_idx > left_idx
        && matches!(
            chars[right_idx - 1].1,
            ')' | ']' | '}' | ',' | ';' | '.' | '!' | '?' | '*' | '_' | ':' | '"' | '\'' | '`'
        )
    {
        // Keep trailing ':' only if it isn't part of a line number (line numbers end in a digit).
        right_idx -= 1;
    }

    if left_idx >= right_idx {
        return ("", chars.len(), 0);
    }
    let byte_start = chars[left_idx].0;
    let byte_end = if right_idx < chars.len() {
        chars[right_idx].0
    } else {
        raw.len()
    };
    (
        &raw[byte_start..byte_end],
        left_idx,
        chars.len() - right_idx,
    )
}

fn extract_markdown_paren(raw: &str, col_offset: usize) -> Option<(usize, usize, String)> {
    let open = raw.find("](")?;
    let rest = &raw[open + 2..];
    let close = rest.find(')')?;
    let inner = &rest[..close];
    if inner.is_empty() {
        return None;
    }
    let start_chars = raw[..open + 2].chars().count();
    let inner_chars = inner.chars().count();
    Some((
        col_offset + start_chars,
        col_offset + start_chars + inner_chars,
        inner.to_owned(),
    ))
}

fn looks_like_reference_token(token: &str) -> bool {
    if token.len() < 2 || token.len() > 512 {
        return false;
    }
    if token.starts_with("file://") {
        return true;
    }
    if token.starts_with('/') || token.starts_with("~/") || token.starts_with("./") || token.starts_with("../") {
        return true;
    }
    if token.contains('/') && !token.starts_with("http://") && !token.starts_with("https://") {
        return true;
    }
    // Plain filename with a known previewable extension (possibly followed by :line or #Lline).
    let (base, _, _) = split_line_suffix(token);
    if let Some((_, ext)) = base.rsplit_once('.') {
        let ext_lower = ext.to_ascii_lowercase();
        return matches!(
            ext_lower.as_str(),
            "rs" | "ts"
                | "tsx"
                | "js"
                | "jsx"
                | "py"
                | "md"
                | "markdown"
                | "json"
                | "toml"
                | "yaml"
                | "yml"
                | "sql"
                | "sh"
                | "bash"
                | "zsh"
                | "kt"
                | "kts"
                | "java"
                | "go"
                | "c"
                | "h"
                | "cpp"
                | "hpp"
                | "css"
                | "scss"
                | "html"
                | "xml"
                | "txt"
                | "log"
                | "csv"
                | "diff"
                | "patch"
                | "tla"
                | "cfg"
                | "ini"
                | "conf"
                | "png"
                | "jpg"
                | "jpeg"
                | "webp"
                | "gif"
                | "bmp"
                | "svg"
                | "pdf"
        );
    }
    false
}

/// Resolves a candidate token (file path, `file://` URI, or path with `:line` / `#L10-L20`).
pub(crate) fn resolve_candidate_token(token: &str, cwd: Option<&Path>) -> Option<PreviewTarget> {
    if token.starts_with("file://") {
        return resolve_uri(token, cwd);
    }
    if token.starts_with("http://") || token.starts_with("https://") {
        return None;
    }

    let (raw_path, line, end_line) = split_line_suffix(token);
    if raw_path.is_empty() || raw_path == "/" || raw_path == "." || raw_path == ".." {
        return None;
    }

    let resolved = resolve_local_path(raw_path, cwd)?;
    Some(PreviewTarget::File {
        path: resolved,
        line,
        end_line,
    })
}

/// Resolves an explicit URI (`file://...` or safe web URL) into a `PreviewTarget`.
pub(crate) fn resolve_uri(uri: &str, cwd: Option<&Path>) -> Option<PreviewTarget> {
    if let Some(rest) = uri.strip_prefix("file://") {
        let without_host = rest.strip_prefix("localhost").unwrap_or(rest);
        let (path_part, line, end_line) = split_line_suffix(without_host);
        let decoded = percent_decode(path_part);
        let resolved = resolve_local_path(&decoded, cwd)?;
        return Some(PreviewTarget::File {
            path: resolved,
            line,
            end_line,
        });
    }
    if crate::app::actions::safe_web_url(uri).is_some() {
        return Some(PreviewTarget::Url(uri.to_owned()));
    }
    resolve_candidate_token(uri, cwd)
}

/// Splits optional `:line`, `:line:col`, `:start-end`, `#L12`, `#L12-L34`, `#L12-34` suffixes.
pub(crate) fn split_line_suffix(raw: &str) -> (&str, Option<usize>, Option<usize>) {
    // Check `#L...` anchor first.
    if let Some((base, anchor)) = raw.rsplit_once('#') {
        if let Some((start, end)) = parse_line_anchor(anchor) {
            return (base, Some(start), end);
        }
    }

    // Check `:line`, `:line:col`, or `:start-end`.
    if let Some((before_last, last)) = raw.rsplit_once(':') {
        if let Some((start, end)) = parse_line_range(last) {
            // Might be `path:line:col` where `before_last` also ends with `:line`.
            if end.is_none() {
                if let Some((path_only, line_str)) = before_last.rsplit_once(':') {
                    if let Ok(line_num) = line_str.parse::<usize>() {
                        if line_num > 0 {
                            return (path_only, Some(line_num), None);
                        }
                    }
                }
            }
            return (before_last, Some(start), end);
        }
    }

    (raw, None, None)
}

fn parse_line_anchor(anchor: &str) -> Option<(usize, Option<usize>)> {
    let stripped = anchor.strip_prefix('L').or_else(|| anchor.strip_prefix('l'))?;
    if let Some((a, b)) = stripped.split_once('-') {
        let start = a.parse::<usize>().ok().filter(|&n| n > 0)?;
        let b_clean = b
            .strip_prefix('L')
            .or_else(|| b.strip_prefix('l'))
            .unwrap_or(b);
        let end = b_clean.parse::<usize>().ok().filter(|&n| n >= start)?;
        Some((start, Some(end)))
    } else {
        let start = stripped.parse::<usize>().ok().filter(|&n| n > 0)?;
        Some((start, None))
    }
}

fn parse_line_range(part: &str) -> Option<(usize, Option<usize>)> {
    if let Some((a, b)) = part.split_once('-') {
        let start = a.parse::<usize>().ok().filter(|&n| n > 0)?;
        let end = b.parse::<usize>().ok().filter(|&n| n >= start)?;
        Some((start, Some(end)))
    } else {
        let start = part.parse::<usize>().ok().filter(|&n| n > 0)?;
        Some((start, None))
    }
}

pub(crate) fn resolve_local_path(raw: &str, cwd: Option<&Path>) -> Option<PathBuf> {
    let expanded = if let Some(rest) = raw.strip_prefix("~/") {
        let home = std::env::var_os("HOME").map(PathBuf::from)?;
        home.join(rest)
    } else {
        let path = PathBuf::from(raw);
        if path.is_absolute() {
            path
        } else {
            let base = cwd?;
            base.join(path)
        }
    };

    if expanded.exists() {
        let canonical = expanded.canonicalize().unwrap_or(expanded);
        if is_noise_system_path(&canonical) {
            return None;
        }
        return Some(canonical);
    }

    // Handle git diff prefixes `a/...` and `b/...`.
    if let Some(stripped) = raw.strip_prefix("a/").or_else(|| raw.strip_prefix("b/")) {
        if let Some(base) = cwd {
            let alt = base.join(stripped);
            if alt.exists() {
                let canonical = alt.canonicalize().unwrap_or(alt);
                if is_noise_system_path(&canonical) {
                    return None;
                }
                return Some(canonical);
            }
        }
    }

    None
}

fn is_noise_system_path(path: &Path) -> bool {
    let s = path.to_string_lossy();
    s == "/"
        || s.starts_with("/dev/")
        || s == "/dev"
        || s.starts_with("/proc/")
        || s == "/proc"
        || s.starts_with("/sys/")
        || s == "/sys"
        || s.starts_with("/run/")
        || s == "/run"
}

fn percent_decode(input: &str) -> String {
    let bytes = input.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' && i + 2 < bytes.len() {
            if let (Some(h), Some(l)) = (hex_val(bytes[i + 1]), hex_val(bytes[i + 2])) {
                out.push((h << 4) | l);
                i += 3;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

fn hex_val(b: u8) -> Option<u8> {
    match b {
        b'0'..=b'9' => Some(b - b'0'),
        b'a'..=b'f' => Some(b - b'a' + 10),
        b'A'..=b'F' => Some(b - b'A' + 10),
        _ => None,
    }
}

/// Scans a plain text line (e.g., inside a Markdown or code preview) for navigable
/// local references so users can follow links recursively Wikipedia-style.
pub(crate) fn find_inline_references_in_text(
    text: &str,
    base_dir: Option<&Path>,
) -> Vec<(usize, usize, PreviewTarget)> {
    let chars: Vec<char> = text.chars().collect();
    let mut out = Vec::new();
    for candidate in find_text_candidates(&chars, 0) {
        if let Some(target) = resolve_candidate_token(&candidate.token, base_dir) {
            out.push((
                usize::from(candidate.span.start_col),
                usize::from(candidate.span.end_col) + 1,
                target,
            ));
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protocol::{CellData, FrameData};

    fn frame_from_lines(lines: &[&str]) -> (FrameData, SurfaceRect) {
        let height = lines.len().max(1) as u16;
        let width = lines
            .iter()
            .map(|l| l.chars().count())
            .max()
            .unwrap_or(1)
            .max(1) as u16;
        let mut cells = Vec::with_capacity(usize::from(width) * usize::from(height));
        for line in lines {
            let mut chars = line.chars();
            for _ in 0..width {
                let ch = chars.next().unwrap_or(' ');
                cells.push(CellData {
                    symbol: ch.to_string(),
                    fg: 0,
                    bg: 0,
                    modifier: 0,
                    skip: false,
                    hyperlink: None,
                });
            }
        }
        let frame = FrameData {
            width,
            height,
            cells,
            cursor: None,
            graphics: Vec::new(),
            hyperlinks: Vec::new(),
        };
        let rect = SurfaceRect {
            x: 0,
            y: 0,
            width,
            height,
        };
        (frame, rect)
    }

    #[test]
    fn splits_line_and_range_suffixes() {
        assert_eq!(split_line_suffix("src/main.rs:42"), ("src/main.rs", Some(42), None));
        assert_eq!(
            split_line_suffix("src/main.rs:42:7"),
            ("src/main.rs", Some(42), None)
        );
        assert_eq!(
            split_line_suffix("src/main.rs:10-25"),
            ("src/main.rs", Some(10), Some(25))
        );
        assert_eq!(
            split_line_suffix("docs/guide.md#L12-L30"),
            ("docs/guide.md", Some(12), Some(30))
        );
        assert_eq!(
            split_line_suffix("docs/guide.md#L5"),
            ("docs/guide.md", Some(5), None)
        );
    }

    #[test]
    fn detects_relative_path_with_line_in_pane_cells() {
        let dir = std::env::temp_dir().join(format!("herdr-preview-detect-{}", std::process::id()));
        let _ = std::fs::create_dir_all(dir.join("src"));
        let file = dir.join("src/demo.rs");
        std::fs::write(&file, "fn main() {}\n").unwrap();

        let (frame, rect) = frame_from_lines(&["Check src/demo.rs:1 for details."]);
        let found = detect_reference_at(&frame, rect, Some(&dir), 10, 0)
            .expect("should detect relative path");
        assert_eq!(
            found.target,
            PreviewTarget::File {
                path: file.canonicalize().unwrap(),
                line: Some(1),
                end_line: None,
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn detects_osc8_file_hyperlink_even_when_label_differs() {
        let dir = std::env::temp_dir().join(format!("herdr-preview-osc8-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("notes.md");
        std::fs::write(&file, "# Hello\n").unwrap();

        let (mut frame, rect) = frame_from_lines(&["Open [notes] now"]);
        frame
            .hyperlinks
            .push(format!("file://{}#L1", file.display()));
        for col in 5..12 {
            frame.cells[col].hyperlink = Some(0);
        }

        let found = detect_reference_at(&frame, rect, Some(&dir), 7, 0)
            .expect("should detect OSC 8 file URI");
        assert_eq!(found.label, "[notes]");
        assert_eq!(
            found.target,
            PreviewTarget::File {
                path: file.canonicalize().unwrap(),
                line: Some(1),
                end_line: None,
            }
        );

        let _ = std::fs::remove_dir_all(&dir);
    }
}
