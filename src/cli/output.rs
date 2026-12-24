//! Console output helpers: rich tables (comfy-table) and colored status lines.

use std::io::{self, Write};

use anyhow::Result;
use colored::Colorize;
use comfy_table::{presets::UTF8_BORDERS_ONLY, Cell, Table};
use serde::Serialize;

use crate::cli::types::StoredMessage;

/// Exit code of a command stopped at a confirmation prompt.
pub const DECLINED_EXIT_CODE: u8 = 3;

/// The error [`confirm`] returns when the user does not confirm. The binary
/// exits with [`DECLINED_EXIT_CODE`] on it, so a script can tell a declined
/// prompt from success and from a failure.
#[derive(Debug)]
pub struct Declined;

impl std::fmt::Display for Declined {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("not confirmed")
    }
}

impl std::error::Error for Declined {}

/// Prompt the user to confirm a destructive action on stdin.
///
/// Prints `<prompt> Type 'yes' to confirm: ` to stderr, so it never mixes
/// into `--json` output, and fails with [`Declined`] unless the user types
/// exactly `yes`. Shared by every `-y/--yes`-gated command so the
/// confirmation UX stays uniform.
pub fn confirm(prompt: &str) -> Result<()> {
    eprint!("{} Type 'yes' to confirm: ", sanitize(prompt));
    io::stderr().flush()?;
    let mut input = String::new();
    io::stdin().read_line(&mut input)?;
    if input.trim() == "yes" {
        Ok(())
    } else {
        dim("Aborted.");
        Err(Declined.into())
    }
}

pub fn print_json<T: Serialize>(data: &T) {
    match serde_json::to_string_pretty(data) {
        Ok(s) => println!("{}", sanitize_json(&s)),
        Err(e) => err(&format!("JSON serialization failed: {}", e)),
    }
}

pub fn print_table(headers: &[&str], rows: &[Vec<String>]) {
    let mut t = Table::new();
    t.load_preset(UTF8_BORDERS_ONLY);
    t.set_header(headers.iter().map(Cell::new));
    for row in rows {
        t.add_row(row.iter().map(|cell| Cell::new(sanitize(cell))));
    }
    println!("{}", t);
}

pub fn success(msg: &str) {
    // Final-result lines stay on stdout — this is the value the user came
    // for and downstream pipes (jq, grep) may want it.
    println!("{} {}", "✓".green().bold(), sanitize(msg));
}

pub fn err(msg: &str) {
    eprintln!("{} {}", "✗".red().bold(), sanitize(msg).red());
}

pub fn warn(msg: &str) {
    eprintln!("{} {}", "!".yellow().bold(), sanitize(msg).yellow());
}

/// Progress / status / dim chrome. Goes to stderr so it doesn't pollute
/// piped JSON or text output. (Older versions of this CLI wrote to stdout
/// and broke `discord dc sync ... | jq`.)
pub fn dim(msg: &str) {
    eprintln!("{}", sanitize(msg).dimmed());
}

pub fn format_message(m: &StoredMessage) -> String {
    let ts = m.timestamp.format("%Y-%m-%d %H:%M:%S").to_string();
    let chan = m.channel_name.as_deref().unwrap_or("");
    let chan_part = if chan.is_empty() {
        String::new()
    } else {
        format!("#{} | ", sanitize(chan))
    };
    let content = m.content.replace('\n', " ");
    format!(
        "{} {}{}: {}",
        ts.dimmed(),
        chan_part.cyan(),
        sanitize(&m.sender_name).bold(),
        sanitize(&content)
    )
}

/// Makes text from Discord safe to print to a terminal.
///
/// Message bodies and names are written by other users, and an ESC, CSI or
/// OSC sequence in them would be run by the terminal (clear the screen, set
/// the clipboard, fake lines). Control characters other than `\n` and `\t`,
/// and the bidi overrides that reorder what is shown, are printed as
/// `\u{..}` escapes instead.
pub fn sanitize(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    for c in text.chars() {
        if is_unsafe(c) {
            out.extend(c.escape_unicode());
        } else {
            out.push(c);
        }
    }
    out
}

/// [`sanitize`] for serialized JSON. serde_json escapes C0 controls but
/// writes C1 controls (U+009B is a one-character CSI) and bidi overrides raw.
/// Those can only occur inside JSON strings, where a `\uXXXX` escape decodes
/// to the same value.
pub fn sanitize_json(json: &str) -> String {
    let mut out = String::with_capacity(json.len());
    for c in json.chars() {
        if is_unsafe(c) {
            out.push_str(&format!("\\u{:04x}", u32::from(c)));
        } else {
            out.push(c);
        }
    }
    out
}

fn is_unsafe(c: char) -> bool {
    (c.is_control() && c != '\n' && c != '\t')
        || matches!(c, '\u{202a}'..='\u{202e}' | '\u{2066}'..='\u{2069}')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_long_message_is_printed_whole() {
        let raw = serde_json::from_value(serde_json::json!({
            "id": "1", "content": format!("{}\n[button: Send]", "x".repeat(4000)),
            "timestamp": "2024-01-01T00:00:00+00:00",
            "author": { "id": "2", "username": "bot" },
        }))
        .unwrap();
        let line = format_message(&StoredMessage::from_raw(&raw, "c"));
        assert!(line.ends_with("x [button: Send]"));
    }

    #[test]
    fn sanitize_escapes_terminal_controls_and_keeps_text() {
        let hostile = "hi\u{1b}]52;c;aGk=\u{7} \u{1b}[2J\r\u{9b}31m \u{202e}cod.exe";
        assert_eq!(
            sanitize(hostile),
            r"hi\u{1b}]52;c;aGk=\u{7} \u{1b}[2J\u{d}\u{9b}31m \u{202e}cod.exe"
        );
        assert_eq!(sanitize("line 1\n\tline 2 ✓ é"), "line 1\n\tline 2 ✓ é");
    }

    #[test]
    fn sanitize_json_keeps_the_value() {
        let value = serde_json::json!({ "content": "a\u{9b}b\u{202e}c\u{1b}d\u{7f}" });
        let json = sanitize_json(&serde_json::to_string_pretty(&value).unwrap());
        assert!(!json.chars().any(is_unsafe), "raw control in {json:?}");
        let parsed: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert_eq!(parsed, value, "the escapes decode to the original text");
    }

    #[test]
    fn format_message_escapes_every_remote_field() {
        let m = StoredMessage {
            msg_id: "1".into(),
            channel_id: "c".into(),
            sender_id: None,
            sender_name: "evil\u{1b}[8m".into(),
            content: "x\u{1b}]0;title\u{7}\ny".into(),
            timestamp: chrono::Utc::now(),
            guild_id: None,
            guild_name: None,
            channel_name: Some("chan\u{9b}2J".into()),
            edited_timestamp: None,
            attachments: Vec::new(),
        };
        // The line carries this crate's own color codes, so look for the
        // remote sequences rather than for any ESC.
        let line = format_message(&m);
        for raw in ["evil\u{1b}", "\u{1b}]0;", "\u{7}", "\u{9b}"] {
            assert!(
                !line.contains(raw),
                "{raw:?} reached the terminal: {line:?}"
            );
        }
        assert!(line.contains(r"x\u{1b}]0;title\u{7} y"), "{line:?}");
    }
}
