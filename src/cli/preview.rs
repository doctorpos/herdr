//! CLI subcommands for pushing files, images, and documents to a pane's
//! floating preview card (`herdr preview push|open|list|clear`).

use std::path::PathBuf;

use crate::preview::{
    clear_tray, detect::split_line_suffix, load_tray, push_tray_item, resolve_tray_dir,
};

pub(super) fn run_preview_command(args: &[String]) -> std::io::Result<i32> {
    match args.first().map(|s| s.as_str()) {
        Some("push") => run_push(&args[1..], false),
        Some("open") => run_push(&args[1..], true),
        Some("list") => run_list(&args[1..]),
        Some("clear") => run_clear(&args[1..]),
        Some("help" | "--help" | "-h") | None => {
            print_preview_help();
            Ok(if args.is_empty() { 2 } else { 0 })
        }
        Some(other) => {
            eprintln!("unknown preview subcommand: {other}");
            print_preview_help();
            Ok(2)
        }
    }
}

fn print_preview_help() {
    println!(
        "\
Show files, images, and documents in the floating preview card

Usage: herdr preview <COMMAND>

Commands:
  open <path[:line[-end]]>   Add an item to the pane tray and open the preview card
  push <path[:line[-end]]>   Add an item to the pane tray without auto-opening
  list                       List items in the pane preview tray
  clear                      Clear the pane preview tray

Options (push/open):
  --title <text>             Custom title shown in the preview header
  --note <text>              Short note or context shown in the card subtitle
  --line <n>                 Jump to and highlight 1-based line number
  --end-line <n>             Optional inclusive end line for range highlight
  --pane <id>                Target pane id (defaults to $HERDR_PANE_ID)
  --open                     Auto-open the preview card (push)
  --json                     Print machine-readable JSON output"
    );
}

fn resolve_pane_id(explicit: Option<String>) -> Result<String, String> {
    if let Some(id) = explicit.filter(|s| !s.trim().is_empty()) {
        return Ok(id);
    }
    if let Ok(env_id) = std::env::var("HERDR_PANE_ID") {
        if !env_id.trim().is_empty() {
            return Ok(env_id);
        }
    }
    Err("no target pane specified; pass --pane <id> or run inside a Herdr pane ($HERDR_PANE_ID)".into())
}

fn resolve_input_path(raw: &str) -> Result<(String, Option<usize>, Option<usize>), String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("path must not be empty".into());
    }
    let (base, parsed_line, parsed_end) = split_line_suffix(trimmed);
    let expanded = if let Some(rest) = base.strip_prefix("~/") {
        let home = std::env::var_os("HOME")
            .map(PathBuf::from)
            .ok_or_else(|| "cannot expand ~/ without HOME set".to_owned())?;
        home.join(rest)
    } else {
        let p = PathBuf::from(base);
        if p.is_absolute() {
            p
        } else {
            std::env::current_dir()
                .map_err(|e| format!("failed to read cwd: {e}"))?
                .join(p)
        }
    };
    if !expanded.exists() {
        return Err(format!("path does not exist: {}", expanded.display()));
    }
    let canonical = expanded.canonicalize().unwrap_or(expanded);
    Ok((canonical.display().to_string(), parsed_line, parsed_end))
}

fn run_push(args: &[String], default_open: bool) -> std::io::Result<i32> {
    let mut raw_path: Option<String> = None;
    let mut title: Option<String> = None;
    let mut note: Option<String> = None;
    let mut line: Option<usize> = None;
    let mut end_line: Option<usize> = None;
    let mut pane_id: Option<String> = None;
    let mut auto_open = default_open;
    let mut json_output = false;

    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--title" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("--title requires a value");
                    return Ok(2);
                };
                title = Some(val.clone());
            }
            "--note" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("--note requires a value");
                    return Ok(2);
                };
                note = Some(val.clone());
            }
            "--line" => {
                i += 1;
                let Some(val) = args.get(i).and_then(|v| v.parse::<usize>().ok()).filter(|&n| n > 0) else {
                    eprintln!("--line requires a positive integer");
                    return Ok(2);
                };
                line = Some(val);
            }
            "--end-line" => {
                i += 1;
                let Some(val) = args.get(i).and_then(|v| v.parse::<usize>().ok()).filter(|&n| n > 0) else {
                    eprintln!("--end-line requires a positive integer");
                    return Ok(2);
                };
                end_line = Some(val);
            }
            "--pane" => {
                i += 1;
                let Some(val) = args.get(i) else {
                    eprintln!("--pane requires a value");
                    return Ok(2);
                };
                pane_id = Some(val.clone());
            }
            "--open" => auto_open = true,
            "--json" => json_output = true,
            "--help" | "-h" => {
                print_preview_help();
                return Ok(0);
            }
            arg if arg.starts_with("--") => {
                eprintln!("unknown flag: {arg}");
                return Ok(2);
            }
            positional => {
                if raw_path.is_some() {
                    eprintln!("unexpected extra argument: {positional}");
                    return Ok(2);
                }
                raw_path = Some(positional.to_owned());
            }
        }
        i += 1;
    }

    let Some(raw_path) = raw_path else {
        eprintln!("usage: herdr preview {} <path> [--title <text>] [--line <n>] [--pane <id>]", if default_open { "open" } else { "push" });
        return Ok(2);
    };

    let pane = match resolve_pane_id(pane_id) {
        Ok(id) => id,
        Err(msg) => {
            eprintln!("{msg}");
            return Ok(1);
        }
    };
    let (resolved_path, parsed_line, parsed_end) = match resolve_input_path(&raw_path) {
        Ok(res) => res,
        Err(msg) => {
            eprintln!("{msg}");
            return Ok(1);
        }
    };

    let final_line = line.or(parsed_line);
    let final_end = end_line.or(parsed_end);
    let tray = push_tray_item(
        &resolve_tray_dir(),
        &pane,
        resolved_path.clone(),
        title,
        note,
        final_line,
        final_end,
        auto_open,
    )?;

    if json_output {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "ok": true,
                "pane_id": pane,
                "path": resolved_path,
                "auto_open": auto_open,
                "tray_count": tray.items.len(),
                "open_seq": tray.open_seq,
            }))
            .unwrap_or_default()
        );
    } else {
        println!(
            "{} {} ({} item{} in pane {pane})",
            if auto_open { "opened" } else { "queued" },
            resolved_path,
            tray.items.len(),
            if tray.items.len() == 1 { "" } else { "s" }
        );
    }
    Ok(0)
}

fn run_list(args: &[String]) -> std::io::Result<i32> {
    let mut pane_id: Option<String> = None;
    let mut json_output = false;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" => {
                i += 1;
                pane_id = args.get(i).cloned();
            }
            "--json" => json_output = true,
            "--help" | "-h" => {
                print_preview_help();
                return Ok(0);
            }
            other => {
                eprintln!("unknown argument: {other}");
                return Ok(2);
            }
        }
        i += 1;
    }

    let pane = match resolve_pane_id(pane_id) {
        Ok(id) => id,
        Err(msg) => {
            eprintln!("{msg}");
            return Ok(1);
        }
    };
    let tray = load_tray(&resolve_tray_dir(), &pane);
    if json_output {
        println!("{}", serde_json::to_string_pretty(&tray).unwrap_or_default());
    } else if tray.items.is_empty() {
        println!("preview tray is empty for pane {pane}");
    } else {
        for (idx, item) in tray.items.iter().enumerate() {
            let title = item.title.as_deref().unwrap_or(&item.path);
            println!("[{}] {} — {}", idx + 1, title, item.path);
        }
    }
    Ok(0)
}

fn run_clear(args: &[String]) -> std::io::Result<i32> {
    let mut pane_id: Option<String> = None;
    let mut i = 0;
    while i < args.len() {
        match args[i].as_str() {
            "--pane" => {
                i += 1;
                pane_id = args.get(i).cloned();
            }
            "--help" | "-h" => {
                print_preview_help();
                return Ok(0);
            }
            other => {
                eprintln!("unknown argument: {other}");
                return Ok(2);
            }
        }
        i += 1;
    }
    let pane = match resolve_pane_id(pane_id) {
        Ok(id) => id,
        Err(msg) => {
            eprintln!("{msg}");
            return Ok(1);
        }
    };
    clear_tray(&resolve_tray_dir(), &pane)?;
    println!("cleared preview tray for pane {pane}");
    Ok(0)
}
