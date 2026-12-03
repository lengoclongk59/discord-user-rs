//! Read the current Discord Local Storage `token` value from a private
//! LevelDB copy. Shared by the Linux and Windows discovery.

use std::path::{Path, PathBuf};

use anyhow::{Context, Result};
use rusty_leveldb::{LdbIterator, Options, DB};
use zeroize::Zeroizing;

use crate::cli::config::looks_like_discord_token;
use crate::cli::output;

/// Prefix of a token that Discord encrypted with Electron `safeStorage`
/// (DPAPI on Windows; libsecret, kwallet or the basic backend on Linux).
pub(super) const ENCRYPTED_PREFIX: &str = "dQw4w9WgXcQ:";

/// The current `token` value of each Discord origin in the LevelDB at `dir`.
pub(super) fn read_tokens(dir: &Path) -> Result<Vec<Zeroizing<String>>> {
    // LevelDB recovery writes files. Never open the live profile with this library.
    // The copy holds the plaintext token: prefer the per-user tmpfs runtime dir,
    // which a killed process cannot leave behind on a persistent /tmp.
    let runtime_dir = std::env::var_os("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute() && p.is_dir());
    let copy = match runtime_dir {
        Some(runtime_dir) => tempfile::tempdir_in(runtime_dir)?,
        None => tempfile::tempdir()?,
    };
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let name = entry.file_name();
        let path = entry.path();
        let needed = name == "CURRENT"
            || name.to_string_lossy().starts_with("MANIFEST-")
            || matches!(
                path.extension().and_then(|s| s.to_str()),
                Some("ldb" | "sst" | "log")
            );
        if needed && entry.file_type()?.is_file() {
            std::fs::copy(path, copy.path().join(name))?;
        }
    }
    let mut tokens = Vec::new();
    {
        let mut db = DB::open(
            copy.path(),
            Options {
                create_if_missing: false,
                ..Options::default()
            },
        )
        .context("Could not open Discord storage copy")?;
        let mut iter = db.new_iter()?;
        while let Some((key, value)) = iter.next() {
            let value = Zeroizing::new(value);
            if let Some(token) = token_record(&key, &value) {
                if !tokens.contains(&token) {
                    tokens.push(token);
                }
            }
        }
    }
    // Drop ignores removal errors; a leftover copy of the token must be
    // reported. The tokens are read by then, and failing here would send
    // Windows to the raw scan, which may pick another account.
    let copy_path = copy.path().display().to_string();
    if let Err(e) = copy.close() {
        output::warn(&format!(
            "Could not remove the temporary storage copy {copy_path} ({e}); \
             delete it, it holds your Discord token"
        ));
    }
    Ok(tokens)
}

fn token_record(key: &[u8], value: &[u8]) -> Option<Zeroizing<String>> {
    // Chromium Local Storage: '_' + origin + NUL + encoding byte + script key.
    let key = key.strip_prefix(b"_")?;
    let end = key.iter().position(|&b| b == 0)?;
    if !matches!(
        &key[..end],
        b"https://discord.com"
            | b"https://ptb.discord.com"
            | b"https://canary.discord.com"
            | b"https://discordapp.com"
    ) {
        return None;
    }
    let script_key = decode_string(&key[end + 1..])?;
    if script_key.as_str() != "token" {
        return None;
    }
    let value = decode_string(value)?;
    let token: String = serde_json::from_str(&value).ok()?;
    let token = Zeroizing::new(token);
    // Keep encrypted tokens: Windows decrypts them, Linux says why it cannot.
    (looks_like_discord_token(&token) || token.starts_with(ENCRYPTED_PREFIX)).then_some(token)
}

fn decode_string(bytes: &[u8]) -> Option<Zeroizing<String>> {
    let (&encoding, data) = bytes.split_first()?;
    match encoding {
        1 => Some(Zeroizing::new(
            data.iter().map(|&b| char::from(b)).collect(),
        )),
        0 if data.len() % 2 == 0 => {
            let words = Zeroizing::new(
                data.as_chunks::<2>()
                    .0
                    .iter()
                    .copied()
                    .map(u16::from_le_bytes)
                    .collect::<Vec<_>>(),
            );
            String::from_utf16(&words).ok().map(Zeroizing::new)
        }
        _ => None,
    }
}

#[cfg(test)]
#[path = "../../../tests/support/linux_auth.rs"]
mod tests;
