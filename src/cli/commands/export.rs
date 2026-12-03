//! `discord export <CHANNEL>` — export messages to file.

use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::Path;

use anyhow::Result;

use crate::cli::args::{ExportArgs, ExportFormat};
use crate::cli::commands::resolve;
use crate::cli::commands::Ctx;
use crate::cli::db::Db;
use crate::cli::output;

pub fn run(ctx: &Ctx, args: ExportArgs) -> Result<()> {
    let db = Db::open(&ctx.db_path)?;

    let channel_id = resolve::resolve_channel_required(&db, &args.channel)?;

    // Validate output path safety before any operations
    if let Some(path) = &args.output {
        use std::path::Component;

        // 1. Check for path traversal attempts
        for component in path.components() {
            if matches!(component, Component::ParentDir) {
                anyhow::bail!("Path traversal not allowed: {}", path.display());
            }
        }

        // 2. Refuse system directories, before asking to overwrite anything.
        let canonical = path.canonicalize().or_else(|_| {
            // The file does not exist yet: check the directory it goes in
            // (`out.json` has the empty parent "").
            path.parent()
                .map(|parent| {
                    if parent.as_os_str().is_empty() {
                        Path::new(".")
                    } else {
                        parent
                    }
                })
                .and_then(|parent| parent.canonicalize().ok())
                .ok_or_else(|| {
                    anyhow::anyhow!("Cannot verify output path safety: {}", path.display())
                })
        })?;
        if is_restricted(&canonical) {
            anyhow::bail!("Cannot write to system directory: {}", canonical.display());
        }

        // 3. Check if file exists and get confirmation
        if path.exists() && !args.yes {
            output::confirm(&format!("File {} exists. Overwrite?", path.display()))?;
        }
    }

    let msgs = db.channel_messages(&channel_id, args.hours)?;

    if msgs.is_empty() {
        output::dim("No messages to export.");
        return Ok(());
    }

    let mut writer: BufWriter<Box<dyn Write>> = if let Some(path) = &args.output {
        BufWriter::new(Box::new(fs::File::create(path)?))
    } else {
        BufWriter::new(Box::new(io::stdout().lock()))
    };

    match args.format {
        ExportFormat::Json => {
            let json = serde_json::to_string_pretty(&msgs)?;
            writeln!(writer, "{}", output::sanitize_json(&json))?;
        }
        ExportFormat::Yaml => {
            use std::io::IsTerminal;

            let yaml = serde_saphyr::to_string(&msgs)?;
            // serde-saphyr escapes control characters but writes bidi
            // overrides raw, and YAML can escape them only in double quotes:
            // a terminal gets them shown as escapes, a file or pipe exact.
            if args.output.is_none() && io::stdout().is_terminal() {
                write!(writer, "{}", output::sanitize(&yaml))?;
            } else {
                write!(writer, "{}", yaml)?;
            }
        }
        ExportFormat::Text => {
            for m in &msgs {
                let ts = m.timestamp.format("%Y-%m-%d %H:%M:%S");
                writeln!(
                    writer,
                    "[{}] {}: {}",
                    ts,
                    output::sanitize(&m.sender_name),
                    output::sanitize(&m.content.replace('\n', " "))
                )?;
            }
        }
    }

    writer.flush()?;

    if let Some(path) = &args.output {
        output::success(&format!(
            "Exported {} messages to {}",
            msgs.len(),
            path.display()
        ));
    }
    Ok(())
}

/// True when `canonical`, a canonicalized path, is in a system directory.
/// Compares whole path components, so `/etcetera` is not `/etc`, and accepts
/// the verbatim `\\?\C:\` form that `canonicalize` returns on Windows.
fn is_restricted(canonical: &Path) -> bool {
    #[cfg(unix)]
    {
        ["/etc", "/sys", "/proc", "/boot", "/dev"]
            .iter()
            .any(|dir| canonical.starts_with(dir))
    }
    #[cfg(windows)]
    {
        let upper = canonical.to_string_lossy().to_uppercase();
        let path = upper.strip_prefix(r"\\?\").unwrap_or(&upper);
        [
            r"C:\WINDOWS",
            r"C:\PROGRAM FILES",
            r"C:\PROGRAM FILES (X86)",
            r"C:\PROGRAMDATA",
            r"C:\BOOT",
        ]
        .iter()
        .any(|dir| {
            path.strip_prefix(dir)
                .is_some_and(|rest| rest.is_empty() || rest.starts_with('\\'))
        })
    }
    #[cfg(not(any(unix, windows)))]
    {
        let _ = canonical;
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn system_directories_are_refused_in_verbatim_form() {
        let windir = Path::new(r"C:\Windows").canonicalize().unwrap();
        assert!(
            windir.to_string_lossy().starts_with(r"\\?\"),
            "canonicalize returns a verbatim path, which the old check missed"
        );
        assert!(is_restricted(&windir.join("System32").join("drivers")));
        assert!(is_restricted(Path::new(r"c:\program files (x86)\x.json")));
        assert!(!is_restricted(Path::new(
            r"\\?\C:\WindowsApps-backup\x.json"
        )));
        assert!(!is_restricted(Path::new(r"\\?\D:\Windows\x.json")));
        assert!(!is_restricted(
            &std::env::temp_dir().canonicalize().unwrap()
        ));
    }

    #[test]
    fn yaml_export_keeps_ids_as_strings() {
        use crate::cli::types::StoredMessage;

        let msg = StoredMessage {
            msg_id: "1234567890123456789".into(),
            channel_id: "987654321098765432".into(),
            sender_id: None,
            sender_name: "alice".into(),
            content: "line one\nkey: value # not a comment".into(),
            timestamp: chrono::Utc::now(),
            guild_id: None,
            guild_name: None,
            channel_name: None,
            edited_timestamp: None,
            attachments: Vec::new(),
        };
        let mut out = Vec::new();
        serde_saphyr::to_io_writer(&mut out, &[msg]).expect("a message serializes");
        let yaml = String::from_utf8(out).expect("YAML output is UTF-8");
        // A bare 19-digit snowflake reads back as a number and loses precision.
        assert!(
            yaml.contains(r#"msg_id: "1234567890123456789""#),
            "the ID must stay a quoted string:\n{yaml}"
        );
    }

    #[cfg(unix)]
    #[test]
    fn system_directories_match_whole_components() {
        assert!(is_restricted(Path::new("/etc/hosts")));
        assert!(is_restricted(Path::new("/dev")));
        assert!(!is_restricted(Path::new("/etcetera/out.json")));
        assert!(!is_restricted(Path::new("/home/u/dev/out.json")));
    }
}
