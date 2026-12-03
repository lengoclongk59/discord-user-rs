//! `discord dc tail <CHANNEL>` — stream messages in real time via the
//! Gateway, persisting MESSAGE_CREATE/UPDATE/DELETE into the local archive.
//!
//! Snapshot policy: with an archive for the channel, the initial REST fetch
//! pages forward from `last_msg_id` until it reaches the present, storing as
//! it goes, and prints the last `--limit` messages. When the DB is empty it
//! stores the most recent `--limit`. Live events are stored only once the
//! snapshot is complete: they are newer, and `dc sync` resumes after the
//! newest stored id, so storing one early would skip what the snapshot had
//! not fetched yet.
//!
//! Persistence is funnelled through a single mpsc channel into a dedicated
//! writer task that owns the SQLite `Db` handle. This replaces an earlier
//! `Arc<tokio::sync::Mutex<Db>>` that held the lock across awaits and
//! serialized live events one row at a time behind every snapshot insert.

use std::future::Future;
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Result};
use chrono::DateTime;
use colored::Colorize;
use tokio::sync::mpsc;

use crate::cli::api::{Api, FetchedPage};
use crate::cli::commands::Ctx;
use crate::cli::config;
use crate::cli::db::Db;
use crate::cli::output;
use crate::cli::types::{ChannelContext, StoredMessage};
use crate::ConnectionStage;

enum DbOp {
    Insert(Vec<StoredMessage>),
    Edit {
        msg_id: String,
        content: String,
        edited_at: Option<String>,
    },
    Delete(String),
}

pub async fn run(ctx: &Ctx, channel: &str, limit: u32, once: bool) -> Result<()> {
    let token = config::resolve_token(ctx.token_flag.clone())?;
    let api = Api::new(&token);

    if once {
        let messages = api.fetch_messages(channel, None, limit).await?;
        for m in &messages {
            println!("{}", output::format_message(m));
        }
        return Ok(());
    }

    let meta = api
        .resolve_channel_context(channel)
        .await
        .unwrap_or_else(|e| {
            output::warn(&format!("could not resolve channel context: {}", e));
            ChannelContext::default()
        });

    // Read the resume cursor synchronously, before spawning the writer task,
    // so there is at most one `Db` handle alive at any moment.
    let last = {
        let db = Db::open(&ctx.db_path)?;
        db.last_msg_id(channel)?
    };

    // All persistence flows through this channel into a single writer task,
    // which starts once the snapshot is stored; live events queue until then.
    let (db_tx, mut db_rx) = mpsc::unbounded_channel::<DbOp>();

    output::dim(&format!(
        "Connecting to Gateway for channel {}... press Ctrl+C to stop",
        channel
    ));

    let target_channel = Arc::new(channel.to_string());
    // `token` is `Zeroizing<String>`; `as_str()` exposes a `&str` that
    // `DiscordUser::new`'s `impl Into<String>` bound accepts (deref coercion
    // does not fire through generic `Into` parameters).
    let mut user = crate::DiscordUser::new(token.as_str());

    // MESSAGE_CREATE — print and persist.
    let _g_create = {
        let ch = Arc::clone(&target_channel);
        let db_tx = db_tx.clone();
        let meta = meta.clone();
        user.on_message_create(move |event| {
            let msg = &event.message;
            if msg.channel_id != *ch {
                return;
            }
            let ts = DateTime::parse_from_rfc3339(&msg.timestamp)
                .map(|t| t.format("%Y-%m-%d %H:%M:%S").to_string())
                .unwrap_or_else(|_| msg.timestamp.clone());
            let sender = msg
                .author
                .global_name
                .as_deref()
                .filter(|s| !s.is_empty())
                .unwrap_or(&msg.author.username);
            let display = msg.content.replace('\n', " ");
            println!("{} {}: {}", ts.dimmed(), sender.bold(), display);

            // Persist via the same DTO path the REST sync uses, so the
            // schema and edit semantics stay consistent.
            let raw = crate::cli::types::MessageRaw {
                id: msg.id.clone(),
                channel_id: Some(msg.channel_id.clone()),
                content: msg.content.clone(),
                timestamp: msg.timestamp.clone(),
                edited_timestamp: msg.edited_timestamp.clone(),
                author: crate::cli::types::AuthorDto {
                    id: msg.author.id.clone(),
                    username: msg.author.username.clone(),
                    global_name: msg.author.global_name.clone(),
                },
                attachments: msg
                    .attachments
                    .iter()
                    .map(|a| crate::cli::types::AttachmentDto {
                        id: a.id.clone(),
                        filename: a.filename.clone(),
                        url: Some(a.url.clone()),
                        content_type: a.content_type.clone(),
                        size: a.size,
                    })
                    .collect(),
                embeds: Vec::new(),
            };
            let stored = StoredMessage::from_raw_with_ctx(&raw, &msg.channel_id, &meta);
            let _ = db_tx.send(DbOp::Insert(vec![stored]));
        })
        .await
    };

    // MESSAGE_UPDATE — print and persist edit.
    let _g_update = {
        let ch = Arc::clone(&target_channel);
        let db_tx = db_tx.clone();
        user.on_message_update(move |event| {
            if event.channel_id != *ch {
                return;
            }
            let Some(content) = event.content.as_deref() else {
                return;
            };
            let display = content.replace('\n', " ");
            println!(
                "{} {} {}: {}",
                "          ".dimmed(),
                event.id.dimmed(),
                "[edited]".yellow(),
                display
            );
            let _ = db_tx.send(DbOp::Edit {
                msg_id: event.id.clone(),
                content: content.to_string(),
                edited_at: event.edited_timestamp.clone(),
            });
        })
        .await
    };

    // MESSAGE_DELETE — annotate the stored row.
    let _g_delete = {
        let ch = Arc::clone(&target_channel);
        let db_tx = db_tx.clone();
        user.on_message_delete(move |event| {
            if event.channel_id != *ch {
                return;
            }
            println!(
                "{} {} {}",
                "          ".dimmed(),
                event.id.dimmed(),
                "[deleted]".red()
            );
            let _ = db_tx.send(DbOp::Delete(event.id.clone()));
        })
        .await
    };

    user.init()
        .await
        .map_err(|e| anyhow!("Gateway connection failed: {}", e))?;
    wait_until_live(&user).await?;

    let snapshot_label = if last.is_some() {
        "since last sync"
    } else {
        "recent"
    };
    // An error here returns before the writer starts, so no live event is
    // stored past a gap.
    let (fetched, shown) =
        store_snapshot(&api, &ctx.db_path, channel, last.as_deref(), limit, &meta).await?;
    if !shown.is_empty() {
        let counts = if shown.len() < fetched {
            format!("{} messages, showing the last {}", fetched, shown.len())
        } else {
            format!("{} messages", fetched)
        };
        output::dim(&format!("--- {} ({}) ---", snapshot_label, counts));
        for m in &shown {
            println!("{}", output::format_message(m));
        }
        output::dim("--- live stream ---");
    }

    let db_path = ctx.db_path.clone();
    let writer_handle = tokio::spawn(async move {
        let mut db = match Db::open(&db_path) {
            Ok(d) => d,
            Err(e) => {
                output::err(&format!("DB writer init failed: {}", e));
                return;
            }
        };
        while let Some(op) = db_rx.recv().await {
            match op {
                DbOp::Insert(msgs) => {
                    if let Err(e) = db.insert_batch(&msgs) {
                        output::err(&format!("persist insert failed: {}", e));
                    }
                }
                DbOp::Edit {
                    msg_id,
                    content,
                    edited_at,
                } => {
                    if let Err(e) = db.apply_edit(&msg_id, Some(&content), edited_at.as_deref()) {
                        output::err(&format!("persist edit failed: {}", e));
                    }
                }
                DbOp::Delete(msg_id) => {
                    if let Err(e) = db.apply_delete(&msg_id) {
                        output::err(&format!("persist delete failed: {}", e));
                    }
                }
            }
        }
    });

    output::dim("Connected. Streaming messages, edits, and deletes...");

    tokio::signal::ctrl_c()
        .await
        .map_err(|e| anyhow!("failed to install Ctrl+C handler: {}", e))?;
    output::dim("\nDisconnecting...");
    user.disconnect().await;

    // Drop the listener guards (each holds a cloned db_tx) and our own
    // sender so the writer task's `recv()` returns None and the task exits
    // cleanly after draining every queued op.
    drop(_g_create);
    drop(_g_update);
    drop(_g_delete);
    drop(db_tx);
    let _ = writer_handle.await;

    output::dim("Stopped.");
    Ok(())
}

/// How long `dc tail` waits for READY before giving up.
const READY_TIMEOUT: Duration = Duration::from_secs(30);

/// Waits for READY. The snapshot must start after the live stream does: a
/// message posted in between would reach neither, and the first live message
/// stored would move the sync cursor past it.
async fn wait_until_live(user: &crate::DiscordUser) -> Result<()> {
    let deadline = Instant::now() + READY_TIMEOUT;
    while user.connection_stage().await != ConnectionStage::Connected {
        if Instant::now() >= deadline {
            return Err(anyhow!(
                "the Gateway was not ready within {}s",
                READY_TIMEOUT.as_secs()
            ));
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    Ok(())
}

/// Messages fetched per catch-up round, stored before the next round starts.
const CATCH_UP_CHUNK: u32 = 1000;

/// Stores the snapshot and returns how many messages it fetched and the
/// newest `limit` of them, oldest first, to print.
///
/// Resuming from `last`, it catches up to the present (see [`catch_up`]).
/// With no archive it stores the newest `limit`.
async fn store_snapshot(
    api: &Api,
    db_path: &Path,
    channel: &str,
    last: Option<&str>,
    limit: u32,
    meta: &ChannelContext,
) -> Result<(usize, Vec<StoredMessage>)> {
    let mut db = Db::open(db_path)?;
    let Some(last) = last else {
        let page = api
            .fetch_messages_page(channel, None, None, limit, meta)
            .await?;
        db.insert_batch(&page.messages)?;
        return Ok((page.messages.len(), page.messages));
    };
    catch_up(
        last,
        limit,
        move |cursor| async move {
            api.fetch_messages_page(channel, Some(&cursor), None, CATCH_UP_CHUNK, meta)
                .await
        },
        |messages| db.insert_batch(messages).map(|_| ()),
    )
    .await
}

/// Pages forward from `cursor` until a page comes back short, storing each
/// page before fetching the next, so a failure keeps the archive contiguous
/// up to the last stored page. Returns how many messages it fetched and the
/// newest `limit` of them, oldest first.
async fn catch_up<Page: Future<Output = Result<FetchedPage>>>(
    cursor: &str,
    limit: u32,
    mut fetch: impl FnMut(String) -> Page,
    mut store: impl FnMut(&[StoredMessage]) -> Result<()>,
) -> Result<(usize, Vec<StoredMessage>)> {
    let mut cursor = cursor.to_owned();
    let mut fetched = 0;
    let mut shown: Vec<StoredMessage> = Vec::new();
    loop {
        let page = fetch(cursor.clone()).await?;
        store(&page.messages)?;
        fetched += page.messages.len();
        let newest = page
            .messages
            .iter()
            .filter_map(|m| m.msg_id.parse::<u64>().ok())
            .max();
        shown.extend(page.messages);
        shown.sort_by_key(|m| m.msg_id.parse::<u64>().unwrap_or(0));
        let excess = shown.len().saturating_sub(limit as usize);
        shown.drain(..excess);
        match newest {
            Some(id) if page.hit_limit => cursor = id.to_string(),
            _ => break,
        }
    }
    Ok((fetched, shown))
}

#[cfg(test)]
mod tests {
    use std::ops::Range;

    use super::*;

    fn message(id: u64) -> StoredMessage {
        StoredMessage {
            msg_id: id.to_string(),
            channel_id: "c".into(),
            sender_id: None,
            sender_name: "a".into(),
            content: String::new(),
            timestamp: chrono::Utc::now(),
            guild_id: None,
            guild_name: None,
            channel_name: None,
            edited_timestamp: None,
            attachments: Vec::new(),
        }
    }

    fn page(ids: Range<u64>, hit_limit: bool) -> FetchedPage {
        FetchedPage {
            messages: ids.map(message).collect(),
            hit_limit,
            oldest_msg_id: None,
        }
    }

    fn ids(messages: &[StoredMessage]) -> Vec<String> {
        messages.iter().map(|m| m.msg_id.clone()).collect()
    }

    #[tokio::test]
    async fn catch_up_stores_every_page_up_to_the_present() {
        let mut pages =
            vec![page(11..14, true), page(14..17, true), page(17..19, false)].into_iter();
        let mut cursors = Vec::new();
        let mut stored = Vec::new();
        let (fetched, shown) = catch_up(
            "10",
            2,
            |cursor| {
                cursors.push(cursor);
                let next = pages.next().expect("no page past the short one");
                async move { Ok(next) }
            },
            |messages| {
                stored.extend(ids(messages));
                Ok(())
            },
        )
        .await
        .unwrap();
        assert_eq!(
            cursors,
            ["10", "13", "16"],
            "each page starts after the last"
        );
        assert_eq!(fetched, 8);
        assert_eq!(
            stored.len(),
            8,
            "nothing between the cursor and now is skipped"
        );
        assert_eq!(
            ids(&shown),
            ["17", "18"],
            "the newest `limit`, oldest first"
        );
    }

    #[tokio::test]
    async fn catch_up_keeps_the_stored_pages_when_a_later_page_fails() {
        let mut calls = 0;
        let mut stored = Vec::new();
        let result = catch_up(
            "10",
            20,
            |_| {
                calls += 1;
                let next = if calls == 1 {
                    Ok(page(11..14, true))
                } else {
                    Err(anyhow!("network down"))
                };
                async move { next }
            },
            |messages| {
                stored.extend(ids(messages));
                Ok(())
            },
        )
        .await;
        assert!(result.is_err(), "the failure reaches the caller");
        assert_eq!(stored, ["11", "12", "13"], "the archive stays contiguous");
    }
}
