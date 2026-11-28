//! Per-pane preview tray so agents can push files, screenshots, or documents
//! to display inside the user's floating Wikipedia-style preview card via
//! `herdr preview push|open|list|clear`, without touching the frozen wire codec.

use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use serde::{Deserialize, Serialize};

const MAX_TRAY_ITEMS: usize = 32;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreviewTrayItem {
    pub(crate) path: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) title: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) note: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) line: Option<usize>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) end_line: Option<usize>,
    pub(crate) added_at_ms: u64,
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct PreviewTray {
    #[serde(default)]
    pub(crate) open_seq: u64,
    #[serde(default)]
    pub(crate) active_index: usize,
    #[serde(default)]
    pub(crate) items: Vec<PreviewTrayItem>,
}

pub(crate) fn resolve_tray_dir() -> PathBuf {
    let config_path = crate::config::config_path();
    let base = config_path
        .parent()
        .map(Path::to_path_buf)
        .unwrap_or_else(std::env::temp_dir);
    base.join("preview-tray")
}

fn pane_tray_path(dir: &Path, pane_id: &str) -> PathBuf {
    let safe: String = pane_id
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    let name = if safe.is_empty() {
        "default".to_owned()
    } else {
        safe
    };
    dir.join(format!("{name}.json"))
}

pub(crate) fn tray_mtime(dir: &Path, pane_id: &str) -> Option<SystemTime> {
    std::fs::metadata(pane_tray_path(dir, pane_id))
        .and_then(|m| m.modified())
        .ok()
}

pub(crate) fn load_tray(dir: &Path, pane_id: &str) -> PreviewTray {
    let path = pane_tray_path(dir, pane_id);
    let Ok(bytes) = std::fs::read(&path) else {
        return PreviewTray::default();
    };
    serde_json::from_slice(&bytes).unwrap_or_default()
}

fn write_tray_atomic(dir: &Path, pane_id: &str, tray: &PreviewTray) -> std::io::Result<()> {
    std::fs::create_dir_all(dir)?;
    let path = pane_tray_path(dir, pane_id);
    let tmp = dir.join(format!(
        ".{}.tmp.{}",
        path.file_name()
            .and_then(|s| s.to_str())
            .unwrap_or("tray"),
        std::process::id()
    ));
    let payload = serde_json::to_vec_pretty(tray)
        .map_err(|err| std::io::Error::other(format!("failed to serialize preview tray: {err}")))?;
    std::fs::write(&tmp, payload)?;
    std::fs::rename(&tmp, &path)?;
    Ok(())
}

pub(crate) fn push_tray_item(
    dir: &Path,
    pane_id: &str,
    path: String,
    title: Option<String>,
    note: Option<String>,
    line: Option<usize>,
    end_line: Option<usize>,
    auto_open: bool,
) -> std::io::Result<PreviewTray> {
    let mut tray = load_tray(dir, pane_id);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64);

    // Replace existing entry with the same path + line if present, keeping the list clean.
    if let Some(pos) = tray
        .items
        .iter()
        .position(|existing| existing.path == path && existing.line == line)
    {
        tray.items.remove(pos);
    }

    tray.items.push(PreviewTrayItem {
        path,
        title,
        note,
        line,
        end_line,
        added_at_ms: now_ms,
    });
    if tray.items.len() > MAX_TRAY_ITEMS {
        let excess = tray.items.len() - MAX_TRAY_ITEMS;
        tray.items.drain(0..excess);
    }
    tray.active_index = tray.items.len().saturating_sub(1);
    if auto_open {
        tray.open_seq = tray.open_seq.saturating_add(1);
    }
    write_tray_atomic(dir, pane_id, &tray)?;
    Ok(tray)
}

pub(crate) fn clear_tray(dir: &Path, pane_id: &str) -> std::io::Result<()> {
    let path = pane_tray_path(dir, pane_id);
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(err) if err.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn tray_push_dedupes_and_increments_open_seq() {
        let dir = std::env::temp_dir().join(format!("herdr-preview-tray-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);

        let first = push_tray_item(
            &dir,
            "w1:p1",
            "/tmp/a.png".into(),
            Some("Shot A".into()),
            None,
            None,
            None,
            false,
        )
        .unwrap();
        assert_eq!(first.open_seq, 0);
        assert_eq!(first.items.len(), 1);

        let second = push_tray_item(
            &dir,
            "w1:p1",
            "/tmp/b.md".into(),
            Some("Doc B".into()),
            Some("Review section 2".into()),
            Some(12),
            Some(20),
            true,
        )
        .unwrap();
        assert_eq!(second.open_seq, 1);
        assert_eq!(second.items.len(), 2);
        assert_eq!(second.active_index, 1);

        let loaded = load_tray(&dir, "w1:p1");
        assert_eq!(loaded, second);

        clear_tray(&dir, "w1:p1").unwrap();
        assert!(load_tray(&dir, "w1:p1").items.is_empty());
        let _ = std::fs::remove_dir_all(&dir);
    }
}
