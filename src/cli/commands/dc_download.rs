//! `discord dc download <CHANNEL>` — download attachments from stored messages.
//!
//! Source of truth is the `attachments` table populated during sync, not
//! a substring scan of `content`. The latter is kept as a fallback for
//! channels that were synced before the v2 schema migration.

use std::collections::HashMap;
use std::fs;
use std::path::{Component, Path, PathBuf};

use anyhow::{anyhow, Result};

use crate::cli::api::WriteApi;
use crate::cli::commands::resolve;
use crate::cli::commands::Ctx;
use crate::cli::config;
use crate::cli::db::Db;
use crate::cli::output;

const MAX_FILENAME_LEN: usize = 200;
/// Windows reserved device names — cannot be used as filenames even with
/// extensions. Matched case-insensitively against the file *stem*.
const WIN_RESERVED: &[&str] = &[
    "CON", "PRN", "AUX", "NUL", "COM1", "COM2", "COM3", "COM4", "COM5", "COM6", "COM7", "COM8",
    "COM9", "LPT1", "LPT2", "LPT3", "LPT4", "LPT5", "LPT6", "LPT7", "LPT8", "LPT9",
];

pub async fn run(ctx: &Ctx, channel: &str, output_dir: &Path, hours: Option<i64>) -> Result<()> {
    let db = Db::open(&ctx.db_path)?;
    let channel_id = resolve::resolve_channel_required(&db, channel)?;

    fs::create_dir_all(output_dir)?;
    // Canonicalize once so the per-file containment check is meaningful
    // even when output_dir contains `..` segments.
    let output_dir_canonical = fs::canonicalize(output_dir)
        .map_err(|e| anyhow!("output dir {}: {}", output_dir.display(), e))?;

    // Primary source: persisted attachment metadata, as (url, id, name).
    let mut entries: Vec<(String, String, String)> = db
        .attachments_for_channel(&channel_id, hours)?
        .into_iter()
        .map(|(_msg, attach_id, filename, url, _ct, _size)| (url, attach_id, filename))
        .collect();

    // Legacy fallback: scan stored content for embedded URLs (covers
    // archives synced before the attachments table existed).
    if entries.is_empty() {
        let msgs = db.channel_messages(&channel_id, hours)?;
        for m in &msgs {
            for word in m.content.split_whitespace() {
                if word.starts_with("https://cdn.discordapp.com/attachments/")
                    || word.starts_with("https://media.discordapp.net/attachments/")
                {
                    // `attachments/<channel>/<attachment>/<name>?ex=..&hm=..`:
                    // the query is the signature, so the URL keeps it.
                    let path = word.split('?').next().unwrap_or(word);
                    let mut segments = path.rsplit('/');
                    let raw = segments.next().unwrap_or("file").to_string();
                    let attach_id = segments.next().unwrap_or_default().to_string();
                    entries.push((word.to_string(), attach_id, raw));
                }
            }
        }
    }

    if entries.is_empty() {
        output::dim("No downloadable attachments found.");
        return Ok(());
    }

    let mut downloaded = 0usize;
    let mut skipped = 0usize;
    let mut errors = 0usize;
    let mut pending: Vec<(&str, String, PathBuf)> = Vec::new();

    for (url, attach_id, raw_name) in &entries {
        let Some(filename) = local_name(attach_id, raw_name) else {
            output::err(&format!(
                "Skipping attachment {:?} with unsafe name {:?}",
                attach_id, raw_name
            ));
            errors += 1;
            continue;
        };

        let dest = output_dir_canonical.join(&filename);
        // Enforce containment after canonicalization. The result is the
        // dest with `.exists()`-relevant semantics but rejecting absolute
        // or `..` components defensively.
        if Path::new(&filename)
            .components()
            .any(|c| !matches!(c, Component::Normal(_)))
        {
            output::err(&format!("Path traversal blocked: {:?}", filename));
            errors += 1;
            continue;
        }
        if dest.exists() {
            skipped += 1;
            continue;
        }
        pending.push((url, filename, dest));
    }

    let urls: Vec<String> = pending.iter().map(|(url, ..)| url.to_string()).collect();
    let refreshed = refresh_urls(ctx, &urls).await;
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(120))
        .build()?;

    for (url, filename, dest) in &pending {
        let url = refreshed.get(*url).map_or(*url, String::as_str);
        match client.get(url).send().await {
            Ok(resp) if resp.status().is_success() => {
                if let Some(len) = resp.content_length() {
                    if len > 100 * 1024 * 1024 {
                        output::err(&format!(
                            "Skipping {} ({}MB, too large)",
                            filename,
                            len / 1_048_576
                        ));
                        errors += 1;
                        continue;
                    }
                }
                match resp.bytes().await {
                    Ok(bytes) => {
                        // An existing file counts as downloaded, so a partly
                        // written one must never take the final name.
                        let part = dest.with_file_name(format!("{}.part", filename));
                        if let Err(e) =
                            fs::write(&part, &bytes).and_then(|()| fs::rename(&part, dest))
                        {
                            let _ = fs::remove_file(&part);
                            output::err(&format!("Write failed {}: {}", filename, e));
                            errors += 1;
                        } else {
                            downloaded += 1;
                        }
                    }
                    Err(e) => {
                        output::err(&format!("Download failed {}: {}", filename, e));
                        errors += 1;
                    }
                }
            }
            Ok(resp) => {
                output::err(&format!("HTTP {} for {}", resp.status(), filename));
                errors += 1;
            }
            Err(e) => {
                output::err(&format!("Request failed {}: {}", filename, e));
                errors += 1;
            }
        }
    }

    if ctx.json {
        output::print_json(&serde_json::json!({
            "found": entries.len(),
            "downloaded": downloaded,
            "already_present": skipped,
            "errors": errors,
            "output_dir": output_dir_canonical.display().to_string(),
        }));
    } else {
        output::success(&format!(
            "Downloaded {} files to {} ({} already present, {} errors)",
            downloaded,
            output_dir_canonical.display(),
            skipped,
            errors,
        ));
    }
    Ok(())
}

/// Signed CDN URLs expire about a day after they were fetched, so ask Discord
/// for fresh ones. Best effort: without a token, or when the call fails, the
/// stored URLs are used, which work while they are still fresh.
async fn refresh_urls(ctx: &Ctx, urls: &[String]) -> HashMap<String, String> {
    let mut refreshed = HashMap::new();
    if urls.is_empty() {
        return refreshed;
    }
    let token = match config::resolve_token(ctx.token_flag.clone()) {
        Ok(token) => token,
        Err(e) => {
            output::warn(&format!(
                "Not refreshing attachment URLs ({e}); expired ones will fail"
            ));
            return refreshed;
        }
    };
    let api = WriteApi::new(&token);
    // Discord's per-request limit.
    for chunk in urls.chunks(50) {
        match api.refresh_attachment_urls(chunk).await {
            Ok(pairs) => refreshed.extend(pairs),
            Err(e) => {
                output::warn(&format!(
                    "Could not refresh attachment URLs ({e}); using the stored ones"
                ));
                break;
            }
        }
    }
    refreshed
}

/// The local file name for an attachment: `<attachment id>_<safe name>`.
/// The id makes the name unique, so an existing file is this attachment,
/// already downloaded, and not another channel's `image.png`.
fn local_name(attach_id: &str, raw_name: &str) -> Option<String> {
    if attach_id.is_empty() || !attach_id.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    Some(format!("{}_{}", attach_id, safe_filename(raw_name)?))
}

/// Reduce a possibly-arbitrary string to a safe local filename or reject.
/// Strips path components, NUL bytes, trailing dots/spaces (Windows), caps
/// length, and rejects Windows reserved device names.
///
/// Both `/` and `\` count as separators on every platform. `Path` only
/// treats `\` as one on Windows, so on Unix `..\evil.exe` would otherwise
/// survive as a single file name — harmless there, and a traversal the
/// moment the download directory is read from Windows.
fn safe_filename(input: &str) -> Option<String> {
    let last = input
        .trim_end_matches(['/', '\\'])
        .rsplit(['/', '\\'])
        .next()?;
    if last.is_empty() {
        return None;
    }
    // file_name() rejects `.` / `..` and drops what only this platform's
    // `Path` knows about (a Windows drive prefix such as `C:`).
    let raw: PathBuf = Path::new(last).file_name()?.into();
    let s = raw.to_str()?.to_string();
    if s.contains('\0') || s.is_empty() {
        return None;
    }
    let mut s = s.trim_end_matches(['.', ' ']).to_string();
    if s.is_empty() {
        return None;
    }
    if s.len() > MAX_FILENAME_LEN {
        // Preserve a reasonably short extension when we have to truncate.
        let ext = Path::new(&s)
            .extension()
            .and_then(|e| e.to_str())
            .filter(|e| e.len() <= MAX_FILENAME_LEN / 2)
            .unwrap_or("");
        s = if ext.is_empty() {
            prefix_within(&s, MAX_FILENAME_LEN).to_string()
        } else {
            let stem = Path::new(&s)
                .file_stem()
                .and_then(|e| e.to_str())
                .unwrap_or("");
            let keep = MAX_FILENAME_LEN - ext.len() - 1;
            format!("{}.{}", prefix_within(stem, keep), ext)
        };
    }
    let stem = Path::new(&s)
        .file_stem()
        .and_then(|e| e.to_str())
        .unwrap_or("");
    if WIN_RESERVED.iter().any(|r| r.eq_ignore_ascii_case(stem)) {
        // Prefix to disambiguate. "nul.png" → "_nul.png".
        return Some(format!("_{}", s));
    }
    Some(s)
}

/// The longest prefix of `s` that fits in `max_bytes` without splitting a
/// character.
fn prefix_within(s: &str, max_bytes: usize) -> &str {
    let end = s
        .char_indices()
        .map(|(i, c)| i + c.len_utf8())
        .take_while(|&end| end <= max_bytes)
        .last()
        .unwrap_or(0);
    &s[..end]
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn caps_length_in_bytes_for_multibyte_names() {
        let long = "ệ".repeat(150);
        let s = safe_filename(&format!("{long}.png")).unwrap();
        assert!(s.len() <= MAX_FILENAME_LEN, "{} bytes", s.len());
        assert!(s.ends_with(".png"));
        assert!(safe_filename(&long).unwrap().len() <= MAX_FILENAME_LEN);
    }

    #[test]
    fn rejects_traversal() {
        assert_eq!(safe_filename("../etc/passwd").as_deref(), Some("passwd"));
        assert_eq!(safe_filename("..\\evil.exe").as_deref(), Some("evil.exe"));
    }

    #[test]
    fn backslash_is_a_separator_on_every_platform() {
        assert_eq!(safe_filename("a\\b\\c.png").as_deref(), Some("c.png"));
        assert_eq!(safe_filename("a/b\\c.png").as_deref(), Some("c.png"));
        assert_eq!(safe_filename("a\\b/c.png").as_deref(), Some("c.png"));
        assert_eq!(
            safe_filename("C:\\Users\\x\\c.png").as_deref(),
            Some("c.png")
        );
        assert_eq!(safe_filename("dir\\").as_deref(), Some("dir"));
        assert_eq!(safe_filename("dir/").as_deref(), Some("dir"));
    }

    #[test]
    fn rejects_names_that_are_only_traversal() {
        assert!(safe_filename("..").is_none());
        assert!(safe_filename("..\\..").is_none());
        assert!(safe_filename("../..").is_none());
        assert!(safe_filename("a\\..").is_none());
        assert!(safe_filename(".").is_none());
        assert!(safe_filename("/").is_none());
        assert!(safe_filename("\\").is_none());
    }

    #[test]
    fn handles_reserved_names() {
        assert_eq!(safe_filename("nul.png").as_deref(), Some("_nul.png"));
        assert_eq!(safe_filename("CON").as_deref(), Some("_CON"));
        assert_eq!(safe_filename("LPT1.txt").as_deref(), Some("_LPT1.txt"));
    }

    #[test]
    fn strips_trailing_dot_and_space() {
        assert_eq!(safe_filename("file...").as_deref(), Some("file"));
        assert_eq!(safe_filename("file  ").as_deref(), Some("file"));
    }

    #[test]
    fn caps_length() {
        let long = "a".repeat(400) + ".png";
        let s = safe_filename(&long).unwrap();
        assert!(s.len() <= MAX_FILENAME_LEN);
        assert!(s.ends_with(".png"));
    }

    #[test]
    fn local_names_are_unique_per_attachment() {
        // Two channels' pasted screenshots are both `image.png`.
        assert_eq!(
            local_name("111", "image.png").as_deref(),
            Some("111_image.png")
        );
        assert_eq!(
            local_name("222", "image.png").as_deref(),
            Some("222_image.png")
        );
        assert_eq!(
            local_name("333", "a/../nul.png").as_deref(),
            Some("333__nul.png")
        );
        assert!(local_name("", "image.png").is_none(), "no id to key on");
        assert!(local_name("1/..", "image.png").is_none());
        assert!(local_name("1", "..").is_none());
    }

    #[test]
    fn rejects_empty_or_nul() {
        assert!(safe_filename("").is_none());
        assert!(safe_filename("\0").is_none());
    }
}
