//! Loads and formats preview documents (images, Markdown, code, diffs, folders,
//! URLs) with LRU caching and internal Wikipedia-style link extraction.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use super::detect::{find_inline_references_in_text, resolve_candidate_token, resolve_uri, PreviewTarget};
use super::image_render::{decode_image_file, is_image_extension, DecodedImage};

/// Maximum text file bytes read into the preview card.
const MAX_TEXT_BYTES: usize = 512 * 1024;
/// Maximum lines formatted into a single document.
const MAX_TEXT_LINES: usize = 4000;
/// Maximum entries listed when previewing a directory.
const MAX_DIR_ENTRIES: usize = 400;
/// Maximum cached documents kept in client memory.
const MAX_CACHE_ENTRIES: usize = 24;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewKind {
    Image,
    Markdown,
    Code,
    Diff,
    Directory,
    Text,
    Url,
    Error,
}

impl PreviewKind {
    pub(crate) fn badge(self) -> &'static str {
        match self {
            Self::Image => "IMG",
            Self::Markdown => "MD",
            Self::Code => "CODE",
            Self::Diff => "DIFF",
            Self::Directory => "DIR",
            Self::Text => "TXT",
            Self::Url => "URL",
            Self::Error => "ERR",
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum PreviewTokenStyle {
    Normal,
    Muted,
    Heading1,
    Heading2,
    Heading3,
    Bold,
    CodeInline,
    CodeBlock,
    Keyword,
    StringLiteral,
    Comment,
    Number,
    Link,
    DiffAdd,
    DiffRemove,
    DiffHunk,
    DirectoryEntry,
    LineNumber,
    Error,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewSpan {
    pub(crate) text: String,
    pub(crate) style: PreviewTokenStyle,
    /// Optional index into `PreviewDocument::links`.
    pub(crate) link_index: Option<usize>,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewLine {
    pub(crate) spans: Vec<PreviewSpan>,
    /// True when this line is within the cited `:line` / `#Lstart-Lend` range.
    pub(crate) highlighted: bool,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PreviewInlineLink {
    pub(crate) line_idx: usize,
    pub(crate) label: String,
    pub(crate) target: PreviewTarget,
}

#[derive(Clone, Debug)]
pub(crate) struct PreviewDocument {
    pub(crate) kind: PreviewKind,
    pub(crate) subtitle: String,
    pub(crate) lines: Vec<PreviewLine>,
    pub(crate) links: Vec<PreviewInlineLink>,
    pub(crate) image: Option<DecodedImage>,
    /// Suggested initial top scroll line (e.g. centering a cited `:line`).
    pub(crate) initial_scroll: usize,
}

#[derive(Default)]
pub(crate) struct PreviewCache {
    entries: HashMap<CacheKey, (u64, PreviewDocument)>,
    clock: u64,
}

#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct CacheKey {
    path: PathBuf,
    line: Option<usize>,
    end_line: Option<usize>,
    mtime: Option<SystemTime>,
    images_enabled: bool,
}

impl PreviewCache {
    pub(crate) fn get_or_load(
        &mut self,
        target: &PreviewTarget,
        images_enabled: bool,
    ) -> PreviewDocument {
        match target {
            PreviewTarget::Url(url) => load_url_preview(url),
            PreviewTarget::File {
                path,
                line,
                end_line,
            } => {
                let mtime = std::fs::metadata(path).and_then(|m| m.modified()).ok();
                let key = CacheKey {
                    path: path.clone(),
                    line: *line,
                    end_line: *end_line,
                    mtime,
                    images_enabled,
                };
                self.clock = self.clock.saturating_add(1);
                if let Some((used, doc)) = self.entries.get_mut(&key) {
                    *used = self.clock;
                    return doc.clone();
                }
                let doc = load_preview(target, images_enabled);
                if self.entries.len() >= MAX_CACHE_ENTRIES {
                    if let Some(oldest_key) = self
                        .entries
                        .iter()
                        .min_by_key(|(_, (used, _))| *used)
                        .map(|(k, _)| k.clone())
                    {
                        self.entries.remove(&oldest_key);
                    }
                }
                self.entries.insert(key, (self.clock, doc.clone()));
                doc
            }
        }
    }
}

pub(crate) fn load_preview(target: &PreviewTarget, images_enabled: bool) -> PreviewDocument {
    match target {
        PreviewTarget::Url(url) => load_url_preview(url),
        PreviewTarget::File {
            path,
            line,
            end_line,
        } => {
            let meta = match std::fs::metadata(path) {
                Ok(m) => m,
                Err(err) => {
                    return error_document(
                        path.display().to_string(),
                        format!("Cannot open {}: {err}", path.display()),
                    );
                }
            };

            if meta.is_dir() {
                return load_directory_preview(path);
            }

            if images_enabled && is_image_extension(path) {
                return match decode_image_file(path) {
                    Ok(image) => {
                        let subtitle = format!(
                            "{} · {}×{} px · {}",
                            image.format_label,
                            image.orig_width,
                            image.orig_height,
                            format_bytes(image.file_bytes),
                        );
                        PreviewDocument {
                            kind: PreviewKind::Image,
                            subtitle,
                            lines: Vec::new(),
                            links: Vec::new(),
                            image: Some(image),
                            initial_scroll: 0,
                        }
                    }
                    Err(err) => error_document(path.display().to_string(), err),
                };
            }

            load_file_text_preview(path, meta.len(), *line, *end_line)
        }
    }
}

fn load_url_preview(url: &str) -> PreviewDocument {
    PreviewDocument {
        kind: PreviewKind::Url,
        subtitle: "External link".into(),
        lines: vec![
            PreviewLine {
                spans: vec![PreviewSpan {
                    text: url.to_owned(),
                    style: PreviewTokenStyle::Link,
                    link_index: None,
                }],
                highlighted: false,
            },
            PreviewLine {
                spans: vec![PreviewSpan {
                    text: "Ctrl+click in the pane to open in your browser.".into(),
                    style: PreviewTokenStyle::Muted,
                    link_index: None,
                }],
                highlighted: false,
            },
        ],
        links: Vec::new(),
        image: None,
        initial_scroll: 0,
    }
}

fn load_directory_preview(dir: &Path) -> PreviewDocument {
    let mut entries: Vec<(bool, String, PathBuf, u64)> = Vec::new();
    let read_dir = match std::fs::read_dir(dir) {
        Ok(rd) => rd,
        Err(err) => {
            return error_document(
                dir.display().to_string(),
                format!("Cannot read folder: {err}"),
            );
        }
    };

    for entry in read_dir.flatten() {
        let path = entry.path();
        let name = entry.file_name().to_string_lossy().into_owned();
        let meta = entry.metadata().ok();
        let is_dir = meta.as_ref().is_some_and(|m| m.is_dir());
        let size = meta.as_ref().map_or(0, |m| m.len());
        entries.push((is_dir, name, path, size));
    }

    entries.sort_by(|a, b| {
        b.0.cmp(&a.0)
            .then_with(|| a.1.to_ascii_lowercase().cmp(&b.1.to_ascii_lowercase()))
    });

    let total = entries.len();
    entries.truncate(MAX_DIR_ENTRIES);

    let mut lines = Vec::with_capacity(entries.len() + 2);
    let mut links = Vec::with_capacity(entries.len() + 1);

    if let Some(parent) = dir.parent() {
        let idx = links.len();
        links.push(PreviewInlineLink {
            line_idx: lines.len(),
            label: "..".into(),
            target: PreviewTarget::File {
                path: parent.to_path_buf(),
                line: None,
                end_line: None,
            },
        });
        lines.push(PreviewLine {
            spans: vec![PreviewSpan {
                text: "▸ ../".into(),
                style: PreviewTokenStyle::DirectoryEntry,
                link_index: Some(idx),
            }],
            highlighted: false,
        });
    }

    for (is_dir, name, path, size) in entries {
        let idx = links.len();
        let icon = if is_dir {
            "▸ "
        } else if is_image_extension(&path) {
            "◈ "
        } else {
            "· "
        };
        let display_name = if is_dir {
            format!("{name}/")
        } else {
            name.clone()
        };
        links.push(PreviewInlineLink {
            line_idx: lines.len(),
            label: display_name.clone(),
            target: PreviewTarget::File {
                path,
                line: None,
                end_line: None,
            },
        });
        let mut spans = vec![PreviewSpan {
            text: format!("{icon}{display_name}"),
            style: if is_dir {
                PreviewTokenStyle::DirectoryEntry
            } else {
                PreviewTokenStyle::Link
            },
            link_index: Some(idx),
        }];
        if !is_dir {
            spans.push(PreviewSpan {
                text: format!("  {}", format_bytes(size)),
                style: PreviewTokenStyle::Muted,
                link_index: None,
            });
        }
        lines.push(PreviewLine {
            spans,
            highlighted: false,
        });
    }

    if total > MAX_DIR_ENTRIES {
        lines.push(PreviewLine {
            spans: vec![PreviewSpan {
                text: format!("… {} more entries not shown", total - MAX_DIR_ENTRIES),
                style: PreviewTokenStyle::Muted,
                link_index: None,
            }],
            highlighted: false,
        });
    }

    PreviewDocument {
        kind: PreviewKind::Directory,
        subtitle: format!("{} · {} items", dir.display(), total),
        lines,
        links,
        image: None,
        initial_scroll: 0,
    }
}

fn load_file_text_preview(
    path: &Path,
    file_len: u64,
    cited_line: Option<usize>,
    cited_end: Option<usize>,
) -> PreviewDocument {
    use std::io::Read as _;

    let file = match std::fs::File::open(path) {
        Ok(f) => f,
        Err(err) => {
            return error_document(
                path.display().to_string(),
                format!("Cannot read file: {err}"),
            );
        }
    };
    let mut raw = Vec::new();
    let _ = file.take(MAX_TEXT_BYTES as u64).read_to_end(&mut raw);

    // Detect NUL bytes in prefix -> binary file summary.
    let probe_len = raw.len().min(4096);
    if raw[..probe_len].contains(&0) {
        return PreviewDocument {
            kind: PreviewKind::Text,
            subtitle: format!("Binary file · {}", format_bytes(file_len)),
            lines: vec![
                PreviewLine {
                    spans: vec![PreviewSpan {
                        text: format!("Binary file ({})", format_bytes(file_len)),
                        style: PreviewTokenStyle::Bold,
                        link_index: None,
                    }],
                    highlighted: false,
                },
                PreviewLine {
                    spans: vec![PreviewSpan {
                        text: format!("Path: {}", path.display()),
                        style: PreviewTokenStyle::Muted,
                        link_index: None,
                    }],
                    highlighted: false,
                },
            ],
            links: Vec::new(),
            image: None,
            initial_scroll: 0,
        };
    }

    let text = String::from_utf8_lossy(&raw);
    let truncated = (file_len as usize) > MAX_TEXT_BYTES;
    let ext = path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .unwrap_or_default();
    let base_dir = path.parent();

    let mut doc = match ext.as_str() {
        "md" | "markdown" | "mdx" => format_markdown(&text, base_dir, cited_line, cited_end),
        "diff" | "patch" => format_diff(&text, base_dir),
        "rs" | "ts" | "tsx" | "js" | "jsx" | "py" | "go" | "kt" | "kts" | "java" | "c" | "h"
        | "cpp" | "hpp" | "sh" | "bash" | "zsh" | "sql" | "json" | "toml" | "yaml" | "yml"
        | "css" | "scss" | "html" | "xml" | "tla" => {
            format_code(&text, &ext, base_dir, cited_line, cited_end)
        }
        _ => format_plain_text(&text, base_dir, cited_line, cited_end),
    };

    if truncated {
        doc.lines.push(PreviewLine {
            spans: vec![PreviewSpan {
                text: format!(
                    "… truncated at {} of {}",
                    format_bytes(MAX_TEXT_BYTES as u64),
                    format_bytes(file_len)
                ),
                style: PreviewTokenStyle::Muted,
                link_index: None,
            }],
            highlighted: false,
        });
    }

    let line_count = text.lines().count();
    doc.subtitle = format!(
        "{} · {} lines · {}",
        path.display(),
        line_count,
        format_bytes(file_len),
    );
    doc
}

fn format_markdown(
    text: &str,
    base_dir: Option<&Path>,
    cited_line: Option<usize>,
    cited_end: Option<usize>,
) -> PreviewDocument {
    let mut lines = Vec::new();
    let mut links = Vec::new();
    let mut in_code_fence = false;
    let mut fence_lang = String::new();
    let mut initial_scroll = 0usize;

    for (idx, raw_line) in text.lines().take(MAX_TEXT_LINES).enumerate() {
        let line_no = idx + 1;
        let highlighted = is_line_highlighted(line_no, cited_line, cited_end);
        if cited_line == Some(line_no) {
            initial_scroll = lines.len().saturating_sub(3);
        }

        let trimmed = raw_line.trim_start();
        if let Some(rest) = trimmed.strip_prefix("```") {
            if !in_code_fence {
                in_code_fence = true;
                fence_lang = rest.trim().to_ascii_lowercase();
                let header = if fence_lang.is_empty() {
                    "─── code ───".to_owned()
                } else {
                    format!("─── {fence_lang} ───")
                };
                lines.push(PreviewLine {
                    spans: vec![PreviewSpan {
                        text: header,
                        style: PreviewTokenStyle::Muted,
                        link_index: None,
                    }],
                    highlighted,
                });
            } else {
                in_code_fence = false;
                fence_lang.clear();
                lines.push(PreviewLine {
                    spans: vec![PreviewSpan {
                        text: "────────────".into(),
                        style: PreviewTokenStyle::Muted,
                        link_index: None,
                    }],
                    highlighted,
                });
            }
            continue;
        }

        if in_code_fence {
            let mut spans = vec![PreviewSpan {
                text: "  ".into(),
                style: PreviewTokenStyle::CodeBlock,
                link_index: None,
            }];
            spans.extend(highlight_code_line(raw_line, &fence_lang));
            lines.push(PreviewLine { spans, highlighted });
            continue;
        }

        if let Some(h1) = trimmed.strip_prefix("# ") {
            lines.push(PreviewLine {
                spans: vec![PreviewSpan {
                    text: h1.to_owned(),
                    style: PreviewTokenStyle::Heading1,
                    link_index: None,
                }],
                highlighted,
            });
            continue;
        }
        if let Some(h2) = trimmed.strip_prefix("## ") {
            lines.push(PreviewLine {
                spans: vec![PreviewSpan {
                    text: h2.to_owned(),
                    style: PreviewTokenStyle::Heading2,
                    link_index: None,
                }],
                highlighted,
            });
            continue;
        }
        if let Some(h3) = trimmed
            .strip_prefix("### ")
            .or_else(|| trimmed.strip_prefix("#### "))
        {
            lines.push(PreviewLine {
                spans: vec![PreviewSpan {
                    text: h3.to_owned(),
                    style: PreviewTokenStyle::Heading3,
                    link_index: None,
                }],
                highlighted,
            });
            continue;
        }
        if trimmed == "---" || trimmed == "***" || trimmed == "___" {
            lines.push(PreviewLine {
                spans: vec![PreviewSpan {
                    text: "────────────────────────────────────────".into(),
                    style: PreviewTokenStyle::Muted,
                    link_index: None,
                }],
                highlighted,
            });
            continue;
        }

        let current_line_idx = lines.len();
        let (prefix_span, body) = if let Some(quoted) = trimmed.strip_prefix("> ") {
            (
                Some(PreviewSpan {
                    text: "│ ".into(),
                    style: PreviewTokenStyle::Heading2,
                    link_index: None,
                }),
                quoted,
            )
        } else if let Some(bullet) = trimmed
            .strip_prefix("- ")
            .or_else(|| trimmed.strip_prefix("* "))
        {
            let indent_len = raw_line.len() - trimmed.len();
            let indent = " ".repeat(indent_len);
            (
                Some(PreviewSpan {
                    text: format!("{indent}• "),
                    style: PreviewTokenStyle::Heading2,
                    link_index: None,
                }),
                bullet,
            )
        } else {
            (None, raw_line)
        };

        let mut spans = Vec::new();
        if let Some(p) = prefix_span {
            spans.push(p);
        }
        parse_markdown_inline(body, base_dir, current_line_idx, &mut spans, &mut links);
        lines.push(PreviewLine { spans, highlighted });
    }

    PreviewDocument {
        kind: PreviewKind::Markdown,
        subtitle: String::new(),
        lines,
        links,
        image: None,
        initial_scroll,
    }
}

fn parse_markdown_inline(
    text: &str,
    base_dir: Option<&Path>,
    line_idx: usize,
    spans: &mut Vec<PreviewSpan>,
    links: &mut Vec<PreviewInlineLink>,
) {
    let bytes = text.as_bytes();
    let mut i = 0;
    let mut plain_start = 0;

    let flush_plain = |from: usize, to: usize, spans: &mut Vec<PreviewSpan>, links: &mut Vec<PreviewInlineLink>| {
        if to <= from {
            return;
        }
        let slice = &text[from..to];
        let inline_refs = find_inline_references_in_text(slice, base_dir);
        if inline_refs.is_empty() {
            spans.push(PreviewSpan {
                text: slice.to_owned(),
                style: PreviewTokenStyle::Normal,
                link_index: None,
            });
            return;
        }
        let chars: Vec<(usize, char)> = slice.char_indices().collect();
        let mut cursor = 0usize;
        for (start_ch, end_ch, target) in inline_refs {
            if start_ch < cursor || end_ch > chars.len() {
                continue;
            }
            if start_ch > cursor {
                let b0 = chars[cursor].0;
                let b1 = chars[start_ch].0;
                spans.push(PreviewSpan {
                    text: slice[b0..b1].to_owned(),
                    style: PreviewTokenStyle::Normal,
                    link_index: None,
                });
            }
            let b0 = chars[start_ch].0;
            let b1 = if end_ch < chars.len() {
                chars[end_ch].0
            } else {
                slice.len()
            };
            let label = slice[b0..b1].to_owned();
            let link_idx = links.len();
            links.push(PreviewInlineLink {
                line_idx,
                label: label.clone(),
                target,
            });
            spans.push(PreviewSpan {
                text: label,
                style: PreviewTokenStyle::Link,
                link_index: Some(link_idx),
            });
            cursor = end_ch;
        }
        if cursor < chars.len() {
            let b0 = chars[cursor].0;
            spans.push(PreviewSpan {
                text: slice[b0..].to_owned(),
                style: PreviewTokenStyle::Normal,
                link_index: None,
            });
        }
    };

    while i < bytes.len() {
        // Markdown image `![alt](dest)` or link `[label](dest)`.
        let is_img = bytes[i] == b'!' && i + 1 < bytes.len() && bytes[i + 1] == b'[';
        if is_img || bytes[i] == b'[' {
            let bracket_start = if is_img { i + 1 } else { i };
            if let Some(close_bracket_rel) = text[bracket_start + 1..].find(']') {
                let close_bracket = bracket_start + 1 + close_bracket_rel;
                if text[close_bracket + 1..].starts_with('(') {
                    if let Some(close_paren_rel) = text[close_bracket + 2..].find(')') {
                        let close_paren = close_bracket + 2 + close_paren_rel;
                        let label_raw = &text[bracket_start + 1..close_bracket];
                        let dest_raw = text[close_bracket + 2..close_paren].trim();
                        if !dest_raw.is_empty() {
                            flush_plain(plain_start, i, spans, links);
                            let resolved = resolve_uri(dest_raw, base_dir)
                                .or_else(|| resolve_candidate_token(dest_raw, base_dir));
                            let display = if is_img {
                                if label_raw.is_empty() {
                                    format!("[IMG] {dest_raw}")
                                } else {
                                    format!("[IMG] {label_raw}")
                                }
                            } else if label_raw.is_empty() {
                                dest_raw.to_owned()
                            } else {
                                label_raw.to_owned()
                            };
                            let link_index = resolved.map(|target| {
                                let idx = links.len();
                                links.push(PreviewInlineLink {
                                    line_idx,
                                    label: display.clone(),
                                    target,
                                });
                                idx
                            });
                            spans.push(PreviewSpan {
                                text: display,
                                style: PreviewTokenStyle::Link,
                                link_index,
                            });
                            i = close_paren + 1;
                            plain_start = i;
                            continue;
                        }
                    }
                }
            }
        }

        // Inline code `` `...` ``
        if bytes[i] == b'`' {
            if let Some(end_rel) = text[i + 1..].find('`') {
                let end = i + 1 + end_rel;
                flush_plain(plain_start, i, spans, links);
                let code = &text[i + 1..end];
                let link_index = resolve_candidate_token(code, base_dir).map(|target| {
                    let idx = links.len();
                    links.push(PreviewInlineLink {
                        line_idx,
                        label: code.to_owned(),
                        target,
                    });
                    idx
                });
                spans.push(PreviewSpan {
                    text: code.to_owned(),
                    style: if link_index.is_some() {
                        PreviewTokenStyle::Link
                    } else {
                        PreviewTokenStyle::CodeInline
                    },
                    link_index,
                });
                i = end + 1;
                plain_start = i;
                continue;
            }
        }

        // Bold `**...**`
        if text[i..].starts_with("**") {
            if let Some(end_rel) = text[i + 2..].find("**") {
                let end = i + 2 + end_rel;
                flush_plain(plain_start, i, spans, links);
                spans.push(PreviewSpan {
                    text: text[i + 2..end].to_owned(),
                    style: PreviewTokenStyle::Bold,
                    link_index: None,
                });
                i = end + 2;
                plain_start = i;
                continue;
            }
        }

        i += text[i..].chars().next().map_or(1, char::len_utf8);
    }

    flush_plain(plain_start, text.len(), spans, links);
}

fn format_diff(text: &str, base_dir: Option<&Path>) -> PreviewDocument {
    let mut lines = Vec::new();
    let mut links = Vec::new();
    for raw_line in text.lines().take(MAX_TEXT_LINES) {
        let style = if raw_line.starts_with("+++") || raw_line.starts_with("---") || raw_line.starts_with("diff ") {
            PreviewTokenStyle::Heading2
        } else if raw_line.starts_with("@@") {
            PreviewTokenStyle::DiffHunk
        } else if raw_line.starts_with('+') {
            PreviewTokenStyle::DiffAdd
        } else if raw_line.starts_with('-') {
            PreviewTokenStyle::DiffRemove
        } else {
            PreviewTokenStyle::Normal
        };
        let mut link_index = None;
        if let Some(path_str) = raw_line
            .strip_prefix("+++ b/")
            .or_else(|| raw_line.strip_prefix("--- a/"))
        {
            if let Some(target) = resolve_candidate_token(path_str.trim(), base_dir) {
                let idx = links.len();
                links.push(PreviewInlineLink {
                    line_idx: lines.len(),
                    label: path_str.trim().to_owned(),
                    target,
                });
                link_index = Some(idx);
            }
        }
        lines.push(PreviewLine {
            spans: vec![PreviewSpan {
                text: raw_line.to_owned(),
                style,
                link_index,
            }],
            highlighted: false,
        });
    }
    PreviewDocument {
        kind: PreviewKind::Diff,
        subtitle: String::new(),
        lines,
        links,
        image: None,
        initial_scroll: 0,
    }
}

fn format_code(
    text: &str,
    ext: &str,
    base_dir: Option<&Path>,
    cited_line: Option<usize>,
    cited_end: Option<usize>,
) -> PreviewDocument {
    let total = text.lines().take(MAX_TEXT_LINES).count();
    let gutter_width = total.max(1).to_string().len().max(2);
    let mut lines = Vec::with_capacity(total);
    let mut links = Vec::new();
    let mut initial_scroll = 0usize;

    for (idx, raw_line) in text.lines().take(MAX_TEXT_LINES).enumerate() {
        let line_no = idx + 1;
        let highlighted = is_line_highlighted(line_no, cited_line, cited_end);
        if cited_line == Some(line_no) {
            initial_scroll = idx.saturating_sub(4);
        }
        let marker = if cited_line == Some(line_no) { "▶" } else { " " };
        let mut spans = vec![PreviewSpan {
            text: format!("{marker}{line_no:>gutter_width$} │ "),
            style: if highlighted {
                PreviewTokenStyle::Heading2
            } else {
                PreviewTokenStyle::LineNumber
            },
            link_index: None,
        }];
        let code_spans = highlight_code_line(raw_line, ext);
        // Attach link metadata if a referenced local path exists on this line.
        let inline_refs = find_inline_references_in_text(raw_line, base_dir);
        if let Some((_, _, target)) = inline_refs.into_iter().next() {
            let link_idx = links.len();
            links.push(PreviewInlineLink {
                line_idx: idx,
                label: target
                    .path()
                    .and_then(|p| p.file_name())
                    .and_then(|s| s.to_str())
                    .unwrap_or("link")
                    .to_owned(),
                target,
            });
            for mut span in code_spans {
                if span.style == PreviewTokenStyle::StringLiteral {
                    span.style = PreviewTokenStyle::Link;
                    span.link_index = Some(link_idx);
                }
                spans.push(span);
            }
        } else {
            spans.extend(code_spans);
        }
        lines.push(PreviewLine { spans, highlighted });
    }

    PreviewDocument {
        kind: PreviewKind::Code,
        subtitle: String::new(),
        lines,
        links,
        image: None,
        initial_scroll,
    }
}

fn format_plain_text(
    text: &str,
    base_dir: Option<&Path>,
    cited_line: Option<usize>,
    cited_end: Option<usize>,
) -> PreviewDocument {
    let mut lines = Vec::new();
    let mut links = Vec::new();
    let mut initial_scroll = 0usize;

    for (idx, raw_line) in text.lines().take(MAX_TEXT_LINES).enumerate() {
        let line_no = idx + 1;
        let highlighted = is_line_highlighted(line_no, cited_line, cited_end);
        if cited_line == Some(line_no) {
            initial_scroll = idx.saturating_sub(4);
        }
        let mut spans = Vec::new();
        parse_markdown_inline(raw_line, base_dir, idx, &mut spans, &mut links);
        lines.push(PreviewLine { spans, highlighted });
    }

    PreviewDocument {
        kind: PreviewKind::Text,
        subtitle: String::new(),
        lines,
        links,
        image: None,
        initial_scroll,
    }
}

fn highlight_code_line(line: &str, ext: &str) -> Vec<PreviewSpan> {
    let trimmed = line.trim_start();
    let hash_comments = matches!(ext, "py" | "sh" | "bash" | "zsh" | "toml" | "yaml" | "yml");
    let dash_comments = matches!(ext, "sql");

    if trimmed.starts_with("//")
        || (hash_comments && trimmed.starts_with('#'))
        || (dash_comments && trimmed.starts_with("--"))
    {
        return vec![PreviewSpan {
            text: line.to_owned(),
            style: PreviewTokenStyle::Comment,
            link_index: None,
        }];
    }

    let mut spans = Vec::new();
    let chars: Vec<(usize, char)> = line.char_indices().collect();
    let mut i = 0;

    while i < chars.len() {
        let (byte_pos, ch) = chars[i];
        // Line comment start
        if ch == '/' && i + 1 < chars.len() && chars[i + 1].1 == '/' {
            spans.push(PreviewSpan {
                text: line[byte_pos..].to_owned(),
                style: PreviewTokenStyle::Comment,
                link_index: None,
            });
            break;
        }
        if hash_comments && ch == '#' {
            spans.push(PreviewSpan {
                text: line[byte_pos..].to_owned(),
                style: PreviewTokenStyle::Comment,
                link_index: None,
            });
            break;
        }
        // Quoted string
        if ch == '"' || ch == '\'' {
            let quote = ch;
            let start = byte_pos;
            i += 1;
            while i < chars.len() {
                if chars[i].1 == '\\' {
                    i += 2;
                    continue;
                }
                if chars[i].1 == quote {
                    i += 1;
                    break;
                }
                i += 1;
            }
            let end = if i < chars.len() {
                chars[i].0
            } else {
                line.len()
            };
            spans.push(PreviewSpan {
                text: line[start..end].to_owned(),
                style: PreviewTokenStyle::StringLiteral,
                link_index: None,
            });
            continue;
        }
        // Number literal
        if ch.is_ascii_digit()
            && (i == 0 || !chars[i - 1].1.is_ascii_alphanumeric() && chars[i - 1].1 != '_')
        {
            let start = byte_pos;
            while i < chars.len()
                && (chars[i].1.is_ascii_alphanumeric() || chars[i].1 == '.' || chars[i].1 == '_')
            {
                i += 1;
            }
            let end = if i < chars.len() {
                chars[i].0
            } else {
                line.len()
            };
            spans.push(PreviewSpan {
                text: line[start..end].to_owned(),
                style: PreviewTokenStyle::Number,
                link_index: None,
            });
            continue;
        }
        // Identifier / keyword
        if ch.is_ascii_alphabetic() || ch == '_' {
            let start = byte_pos;
            while i < chars.len() && (chars[i].1.is_ascii_alphanumeric() || chars[i].1 == '_') {
                i += 1;
            }
            let end = if i < chars.len() {
                chars[i].0
            } else {
                line.len()
            };
            let word = &line[start..end];
            let style = if is_keyword(word, ext) {
                PreviewTokenStyle::Keyword
            } else {
                PreviewTokenStyle::Normal
            };
            spans.push(PreviewSpan {
                text: word.to_owned(),
                style,
                link_index: None,
            });
            continue;
        }

        // Plain punctuation / whitespace run
        let start = byte_pos;
        i += 1;
        while i < chars.len() {
            let c = chars[i].1;
            if c.is_ascii_alphanumeric()
                || c == '_'
                || c == '"'
                || c == '\''
                || c == '/'
                || (hash_comments && c == '#')
            {
                break;
            }
            i += 1;
        }
        let end = if i < chars.len() {
            chars[i].0
        } else {
            line.len()
        };
        spans.push(PreviewSpan {
            text: line[start..end].to_owned(),
            style: PreviewTokenStyle::Normal,
            link_index: None,
        });
    }

    spans
}

fn is_keyword(word: &str, ext: &str) -> bool {
    match ext {
        "rs" => matches!(
            word,
            "fn" | "pub"
                | "struct"
                | "enum"
                | "impl"
                | "trait"
                | "let"
                | "mut"
                | "const"
                | "use"
                | "mod"
                | "if"
                | "else"
                | "match"
                | "for"
                | "while"
                | "loop"
                | "return"
                | "async"
                | "await"
                | "where"
                | "true"
                | "false"
                | "Self"
                | "self"
                | "crate"
                | "super"
        ),
        "ts" | "tsx" | "js" | "jsx" => matches!(
            word,
            "function"
                | "const"
                | "let"
                | "var"
                | "export"
                | "import"
                | "from"
                | "type"
                | "interface"
                | "class"
                | "return"
                | "if"
                | "else"
                | "for"
                | "while"
                | "async"
                | "await"
                | "new"
                | "true"
                | "false"
                | "null"
                | "undefined"
        ),
        "py" => matches!(
            word,
            "def"
                | "class"
                | "import"
                | "from"
                | "return"
                | "if"
                | "elif"
                | "else"
                | "for"
                | "while"
                | "with"
                | "as"
                | "try"
                | "except"
                | "async"
                | "await"
                | "True"
                | "False"
                | "None"
        ),
        "sql" => matches!(
            word.to_ascii_uppercase().as_str(),
            "SELECT"
                | "FROM"
                | "WHERE"
                | "INSERT"
                | "INTO"
                | "UPDATE"
                | "DELETE"
                | "CREATE"
                | "TABLE"
                | "ALTER"
                | "JOIN"
                | "ON"
                | "GROUP"
                | "ORDER"
                | "BY"
                | "LIMIT"
                | "AND"
                | "OR"
                | "NOT"
                | "NULL"
        ),
        "json" | "toml" | "yaml" | "yml" => matches!(word, "true" | "false" | "null"),
        _ => matches!(
            word,
            "if" | "else" | "for" | "while" | "return" | "func" | "fun" | "val" | "var" | "class" | "true" | "false"
        ),
    }
}

fn is_line_highlighted(
    line_no: usize,
    cited_line: Option<usize>,
    cited_end: Option<usize>,
) -> bool {
    match (cited_line, cited_end) {
        (Some(start), Some(end)) => line_no >= start && line_no <= end,
        (Some(start), None) => line_no == start,
        _ => false,
    }
}

fn error_document(subtitle: String, message: String) -> PreviewDocument {
    PreviewDocument {
        kind: PreviewKind::Error,
        subtitle,
        lines: vec![PreviewLine {
            spans: vec![PreviewSpan {
                text: message,
                style: PreviewTokenStyle::Error,
                link_index: None,
            }],
            highlighted: false,
        }],
        links: Vec::new(),
        image: None,
        initial_scroll: 0,
    }
}

fn format_bytes(bytes: u64) -> String {
    if bytes < 1024 {
        format!("{bytes} B")
    } else if bytes < 1024 * 1024 {
        format!("{:.1} KB", bytes as f64 / 1024.0)
    } else {
        format!("{:.1} MB", bytes as f64 / (1024.0 * 1024.0))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn markdown_extracts_internal_file_links_for_recursive_navigation() {
        let dir = std::env::temp_dir().join(format!("herdr-preview-md-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let child = dir.join("child.md");
        std::fs::write(&child, "# Child\n").unwrap();
        let parent = dir.join("index.md");
        std::fs::write(&parent, "# Title\nSee [details](child.md) and **bold**.\n").unwrap();

        let doc = load_preview(
            &PreviewTarget::File {
                path: parent,
                line: None,
                end_line: None,
            },
            true,
        );
        assert_eq!(doc.kind, PreviewKind::Markdown);
        assert_eq!(doc.links.len(), 1);
        assert_eq!(doc.links[0].label, "details");
        assert_eq!(
            doc.links[0].target.path().unwrap(),
            child.canonicalize().unwrap()
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn code_preview_highlights_and_centers_cited_line_range() {
        let dir = std::env::temp_dir().join(format!("herdr-preview-code-{}", std::process::id()));
        let _ = std::fs::create_dir_all(&dir);
        let file = dir.join("sample.rs");
        let content: String = (1..=30).map(|i| format!("let x_{i} = {i};\n")).collect();
        std::fs::write(&file, content).unwrap();

        let doc = load_preview(
            &PreviewTarget::File {
                path: file,
                line: Some(15),
                end_line: Some(18),
            },
            true,
        );
        assert_eq!(doc.kind, PreviewKind::Code);
        assert_eq!(doc.initial_scroll, 10);
        assert!(doc.lines[14].highlighted);
        assert!(doc.lines[17].highlighted);
        assert!(!doc.lines[18].highlighted);

        let _ = std::fs::remove_dir_all(&dir);
    }
}
