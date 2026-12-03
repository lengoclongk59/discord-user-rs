//! Read the active Discord Local Storage token from a private LevelDB copy.

use std::path::{Path, PathBuf};

use anyhow::{bail, Context, Result};

use super::local_storage::{read_tokens, ENCRYPTED_PREFIX};
use super::{validate_token, DiscoveredToken};

pub async fn find_and_save_token() -> Result<DiscoveredToken> {
    let home = PathBuf::from(std::env::var_os("HOME").context("HOME is not set")?);
    let config = std::env::var_os("XDG_CONFIG_HOME")
        .map(PathBuf::from)
        .filter(|p| p.is_absolute())
        .unwrap_or_else(|| home.join(".config"));
    let mut failures: Vec<String> = Vec::new();
    for dir in storage_dirs(&home, &config) {
        if !dir.is_dir() {
            continue;
        }
        let source = dir.display().to_string();
        let tokens = match tokio::task::spawn_blocking(move || read_tokens(&dir)).await? {
            Ok(tokens) => tokens,
            Err(e) => {
                failures.push(format!(
                    "could not read {source} ({e:#}); close Discord and retry"
                ));
                continue;
            }
        };
        for token in tokens {
            if token.starts_with(ENCRYPTED_PREFIX) {
                failures.push(format!(
                    "{source} holds an encrypted token (OS keyring storage), which is not supported"
                ));
                continue;
            }
            // Only a rejection moves on to the next token: after a 429, 5xx or
            // network error the next one fails the same way, or belongs to
            // another account than the active one.
            let me = validate_token(&token)
                .await
                .with_context(|| format!("could not validate the token from {source}"))?;
            match me {
                Some(me) => {
                    return Ok(DiscoveredToken {
                        token: token.to_string(),
                        source,
                        username: me.global_name.unwrap_or(me.username),
                    })
                }
                None => failures.push(format!("Discord rejected a stored token from {source}")),
            }
        }
    }
    if failures.is_empty() {
        bail!(
            "No Discord desktop token found. Log into the Discord desktop app, \
             or set $DISCORD_TOKEN / pass --token <T>."
        );
    }
    bail!(
        "No usable Discord desktop token found:\n- {}\nSet $DISCORD_TOKEN or pass --token <T>.",
        failures.join("\n- ")
    )
}

fn storage_dirs(home: &Path, config: &Path) -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for (name, app_id) in [
        ("discord", "com.discordapp.Discord"),
        ("discordptb", "com.discordapp.DiscordPTB"),
        ("discordcanary", "com.discordapp.DiscordCanary"),
    ] {
        for root in [
            config.to_path_buf(),
            home.join(".var/app").join(app_id).join("config"),
        ] {
            dirs.push(root.join(name).join("Local Storage/leveldb"));
        }
    }
    dirs.push(home.join("snap/discord/current/.config/discord/Local Storage/leveldb"));
    dirs
}
