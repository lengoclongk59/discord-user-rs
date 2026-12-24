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
//! A new gateway session (a READY after the first, when the old session
//! could not be resumed) does not replay what was posted while it was down,
//! so the writer catches up from the newest stored message again before it
//! stores the live messages queued behind that READY.
//!
//! Persistence is funnelled through a single mpsc channel into a dedicated
//! writer task that owns the SQLite `Db` handle. This replaces an earlier
//! `Arc<tokio::sync::Mutex<Db>>` that held the lock across awaits and
//! serialized live events one row at a time behind every snapshot insert.
//! The first failed write stops the command: storing later messages would
//! move the `dc sync` cursor past the one that was lost.

use std::collections::VecDeque;
use std::future::Future;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{anyhow, Context, Result};
use chrono::DateTime;
use colored::Colorize;
use serde_json::json;
use tokio::sync::mpsc;

use crate::cli::api::{Api, FetchedPage};
use crate::cli::commands::Ctx;
use crate::cli::config;
use crate::cli::db::Db;
use crate::cli::output;
use crate::cli::types::{self, ChannelContext, MessageRaw, StoredMessage};
use crate::typed_events::MessageUpdateEvent;
use crate::types::message::Message;
use crate::ConnectionStage;

enum DbOp {
    Insert(Vec<StoredMessage>),
    Change {
        msg_id: String,
        change: Change,
    },
    /// A new gateway session started; fetch what the old one missed.
    Resync,
}

/// A live edit or delete of a stored message.
enum Change {
    Edit {
        content: String,
        edited_at: Option<String>,
    },
    Delete,
}

pub async fn run(ctx: &Ctx, channel: &str, limit: u32, once: bool) -> Result<()> {
    use crate::context::DiscordContext;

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

    // One `Db` handle for the whole command: it reads the resume cursor,
    // stores the snapshot, then moves into the writer task.
    let mut db = Db::open(&ctx.db_path)?;
    let last = db.last_msg_id(channel)?;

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

            // Print and persist via the same DTO path the REST sync uses, so
            // the text, schema and edit semantics stay consistent.
            let stored =
                StoredMessage::from_raw_with_ctx(&message_raw(msg), &msg.channel_id, &meta);
            println!(
                "{} {}: {}",
                ts.dimmed(),
                output::sanitize(sender).bold(),
                output::sanitize(&stored.content.replace('\n', " "))
            );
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
            let content = edited_content(&event, content);
            // An update without edited_timestamp is Discord adding an embed
            // (a link preview), not an edit by the author.
            if event.edited_timestamp.is_some() {
                println!(
                    "{} {} {}: {}",
                    "          ".dimmed(),
                    output::sanitize(&event.id).dimmed(),
                    "[edited]".yellow(),
                    output::sanitize(&content.replace('\n', " "))
                );
            }
            let _ = db_tx.send(DbOp::Change {
                msg_id: event.id.clone(),
                change: Change::Edit {
                    content,
                    edited_at: event.edited_timestamp.clone(),
                },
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
                output::sanitize(&event.id).dimmed(),
                "[deleted]".red()
            );
            let _ = db_tx.send(DbOp::Change {
                msg_id: event.id.clone(),
                change: Change::Delete,
            });
        })
        .await
    };

    // READY — a later one is a new session. Inline, so the resync is queued
    // ahead of every message of that session.
    let _g_ready = {
        let db_tx = db_tx.clone();
        let first = AtomicBool::new(true);
        user.events().on_event_inline("READY", move |_| {
            if !first.swap(false, Ordering::Relaxed) {
                let _ = db_tx.send(DbOp::Resync);
            }
        })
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
        store_snapshot(&api, &mut db, channel, last.as_deref(), limit, &meta).await?;
    print_caught_up(snapshot_label, fetched, &shown);

    let channel_id = channel.to_owned();
    let mut writer = tokio::spawn(async move {
        write_ops(&mut db, &mut db_rx, &channel_id, limit, |cursor| {
            fetch_after(&api, &channel_id, &meta, cursor)
        })
        .await
    });

    output::dim("Connected. Streaming messages, edits, and deletes...");

    // The writer ends early only when a write fails.
    let stopped = tokio::select! {
        signal = tokio::signal::ctrl_c() => {
            signal.map_err(|e| anyhow!("failed to install Ctrl+C handler: {}", e))?;
            None
        }
        result = &mut writer => Some(result),
    };
    output::dim("\nDisconnecting...");
    user.disconnect().await;

    // Drop the listener guards (each holds a cloned db_tx) and our own
    // sender so the writer task's `recv()` returns None and the task exits
    // cleanly after draining every queued op.
    drop(_g_create);
    drop(_g_update);
    drop(_g_delete);
    drop(_g_ready);
    drop(db_tx);
    let result = match stopped {
        Some(result) => result,
        None => writer.await,
    };
    result
        .map_err(|e| anyhow!("the archive writer failed: {}", e))?
        .with_context(|| {
            format!(
                "stopped archiving; `dc sync {}` fetches what was not stored",
                channel
            )
        })?;

    output::dim("Stopped.");
    Ok(())
}

/// Prints a snapshot or catch-up: `fetched` messages, of which `shown`.
fn print_caught_up(label: &str, fetched: usize, shown: &[StoredMessage]) {
    if shown.is_empty() {
        return;
    }
    let counts = if shown.len() < fetched {
        format!("{} messages, showing the last {}", fetched, shown.len())
    } else {
        format!("{} messages", fetched)
    };
    output::dim(&format!("--- {} ({}) ---", label, counts));
    for m in shown {
        println!("{}", output::format_message(m));
    }
    output::dim("--- live stream ---");
}

/// The writer: applies `ops` in order until every sender is gone, and
/// returns the first failure. On [`DbOp::Resync`] it catches up from the
/// newest stored message with `fetch` (see [`catch_up`]) before it applies
/// the ops queued behind it.
async fn write_ops<Page: Future<Output = Result<FetchedPage>>>(
    db: &mut Db,
    ops: &mut mpsc::UnboundedReceiver<DbOp>,
    channel: &str,
    limit: u32,
    mut fetch: impl FnMut(String) -> Page,
) -> Result<()> {
    let mut held = VecDeque::new();
    while let Some(op) = ops.recv().await {
        if !matches!(op, DbOp::Resync) {
            apply(db, &mut held, op)?;
            continue;
        }
        // shortcut: with nothing stored for the channel there is no cursor to
        // resume from, so what an empty channel got during the outage is left
        // to `dc history`.
        let Some(last) = db.last_msg_id(channel)? else {
            continue;
        };
        output::warn("the gateway started a new session; fetching what it missed");
        let (fetched, shown) = catch_up(&last, limit, &mut fetch, |messages| {
            db.insert_batch(messages).map(|_| ())
        })
        .await
        .context("could not fetch the messages posted while the gateway reconnected")?;
        print_caught_up("missed while reconnecting", fetched, &shown);
    }
    Ok(())
}

/// A live message in the form a REST sync reads it.
fn message_raw(msg: &Message) -> MessageRaw {
    serde_json::from_value(json!(msg)).expect("a message has every field of a REST row")
}

/// The stored content of an edited message with the text `text`. The update
/// carries the whole message, so it is rebuilt the way a synced row is, with
/// its file, embed, component, forward, sticker and poll lines.
fn edited_content(event: &MessageUpdateEvent, text: &str) -> String {
    let forwarded = event.message_snapshots.iter().flatten().map(|s| {
        let m = &s.message;
        let embeds: Vec<_> = m.embeds.iter().flatten().map(|e| json!(e)).collect();
        types::archived_content(
            m.content.as_deref().unwrap_or_default(),
            m.attachments.iter().flatten().map(|a| a.filename.as_str()),
            &embeds,
            m.components.as_deref().unwrap_or_default(),
            [],
        )
    });
    let markers = types::content_markers(
        forwarded,
        event
            .sticker_items
            .iter()
            .flatten()
            .map(|s| s.name.as_str()),
        event.poll.as_ref().and_then(|p| p.question.text.as_deref()),
    );
    types::archived_content(
        text,
        event
            .attachments
            .iter()
            .filter_map(|a| a["filename"].as_str()),
        &event.embeds,
        &event.components,
        markers,
    )
}

/// How many changes to unknown messages the writer keeps waiting for an
/// insert. Most are edits of messages older than the archive, which never
/// come, so the oldest is dropped past this.
const MAX_HELD_CHANGES: usize = 1000;

/// Applies one op in the writer. Each listener callback runs as its own
/// task, so an edit or delete can reach the writer before the insert of its
/// message; a change that finds no row is held and applied right after the
/// insert that stores it.
fn apply(db: &mut Db, held: &mut VecDeque<(String, Change)>, op: DbOp) -> Result<()> {
    match op {
        DbOp::Insert(msgs) => {
            db.insert_batch(&msgs)?;
            let (ready, waiting): (VecDeque<_>, VecDeque<_>) = held
                .drain(..)
                .partition(|(id, _)| msgs.iter().any(|m| m.msg_id == *id));
            *held = waiting;
            for (msg_id, change) in ready {
                apply_change(db, &msg_id, &change)?;
            }
        }
        DbOp::Change { msg_id, change } => {
            if !apply_change(db, &msg_id, &change)? {
                if held.len() == MAX_HELD_CHANGES {
                    held.pop_front();
                }
                held.push_back((msg_id, change));
            }
        }
        DbOp::Resync => unreachable!("write_ops runs a resync itself, it needs the network"),
    }
    Ok(())
}

/// Returns false when no stored row has `msg_id`.
fn apply_change(db: &Db, msg_id: &str, change: &Change) -> Result<bool> {
    match change {
        Change::Edit { content, edited_at } => {
            db.apply_edit(msg_id, Some(content), edited_at.as_deref())
        }
        Change::Delete => db.apply_delete(msg_id),
    }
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
    db: &mut Db,
    channel: &str,
    last: Option<&str>,
    limit: u32,
    meta: &ChannelContext,
) -> Result<(usize, Vec<StoredMessage>)> {
    let Some(last) = last else {
        let page = api
            .fetch_messages_page(channel, None, None, limit, meta, |_| Ok(()))
            .await?;
        db.insert_batch(&page.messages)?;
        return Ok((page.messages.len(), page.messages));
    };
    catch_up(
        last,
        limit,
        |cursor| fetch_after(api, channel, meta, cursor),
        |messages| db.insert_batch(messages).map(|_| ()),
    )
    .await
}

/// One catch-up round: up to [`CATCH_UP_CHUNK`] messages after `cursor`.
async fn fetch_after(
    api: &Api,
    channel: &str,
    meta: &ChannelContext,
    cursor: String,
) -> Result<FetchedPage> {
    api.fetch_messages_page(channel, Some(&cursor), None, CATCH_UP_CHUNK, meta, |_| {
        Ok(())
    })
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

    #[test]
    fn an_edit_keeps_the_forward_sticker_and_poll_lines() {
        let event: MessageUpdateEvent = serde_json::from_value(serde_json::json!({
            "id": "1", "channel_id": "c", "content": "edited",
            "attachments": [{ "id": "2", "filename": "b.png" }],
            "message_snapshots": [{ "message": {
                "type": 0, "content": "original text",
                "timestamp": "2024-01-01T00:00:00+00:00",
                "attachments": [{
                    "id": "3", "filename": "a.png", "size": 1, "url": "u", "proxy_url": "p"
                }],
            }}],
            "sticker_items": [{ "id": "4", "name": "wave", "format_type": 1 }],
            "poll": { "question": { "text": "lunch?" }, "answers": [] },
        }))
        .expect("the update parses");
        assert_eq!(
            edited_content(&event, "edited"),
            "edited\n[attachment: b.png]\n[forwarded] original text\n[attachment: a.png]\n\
             [sticker: wave]\n[poll: lunch?]"
        );
    }

    #[test]
    fn a_live_message_is_archived_like_a_synced_one() {
        let bare = json!({
            "id": "1", "channel_id": "c", "content": "", "type": 0,
            "timestamp": "2024-01-01T00:00:00+00:00",
            "author": { "id": "2", "username": "bot" },
        });
        let mut full = bare.clone();
        full.as_object_mut().unwrap().extend(
            json!({
                "content": "text",
                "edited_timestamp": "2024-01-01T00:00:01+00:00",
                "attachments": [{
                    "id": "3", "filename": "a.png", "size": 1, "url": "u", "proxy_url": "p"
                }],
                "embeds": [{ "title": "Build", "description": "passed" }],
                "components": [{ "type": 10, "content": "card" }],
                "message_snapshots": [{ "message": {
                    "type": 0, "timestamp": "2024-01-01T00:00:00+00:00",
                    "embeds": [{ "description": "quoted" }],
                    "components": [{ "type": 10, "content": "inner" }],
                }}],
                "sticker_items": [{ "id": "4", "name": "wave", "format_type": 1 }],
                "poll": { "question": { "text": "lunch?" }, "answers": [] },
            })
            .as_object()
            .unwrap()
            .clone(),
        );
        for payload in [bare, full] {
            let live: Message = serde_json::from_value(payload.clone()).unwrap();
            let synced: MessageRaw = serde_json::from_value(payload).unwrap();
            assert_eq!(
                json!(StoredMessage::from_raw(&message_raw(&live), "c")),
                json!(StoredMessage::from_raw(&synced, "c"))
            );
        }
    }

    #[test]
    fn an_edited_card_keeps_its_text() {
        let event: MessageUpdateEvent = serde_json::from_value(json!({
            "id": "1", "channel_id": "c", "content": "", "type": 0,
            "timestamp": "2024-01-01T00:00:00+00:00",
            "author": { "id": "2", "username": "bot" },
            "embeds": [{ "title": "Build", "description": "passed" }],
            "components": [{ "type": 17, "components": [{ "type": 10, "content": "Working" }] }],
            "message_snapshots": [{ "message": {
                "type": 0, "timestamp": "2024-01-01T00:00:00+00:00",
                "embeds": [{ "description": "quoted" }],
                "components": [{ "type": 10, "content": "card" }],
            }}],
        }))
        .expect("the update parses");
        assert_eq!(
            edited_content(&event, ""),
            "[embed: Build]\npassed\nWorking\n[forwarded] [embed]\nquoted\ncard"
        );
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

    #[test]
    fn a_change_that_overtakes_its_insert_is_applied_after_it() {
        let mut db = Db::open_in_memory().unwrap();
        let mut held = VecDeque::new();
        let edit = DbOp::Change {
            msg_id: "1".into(),
            change: Change::Edit {
                content: "edited".into(),
                edited_at: Some("2024-01-01T00:00:01+00:00".into()),
            },
        };
        let delete = DbOp::Change {
            msg_id: "2".into(),
            change: Change::Delete,
        };
        apply(&mut db, &mut held, edit).unwrap();
        apply(&mut db, &mut held, delete).unwrap();
        assert_eq!(held.len(), 2, "no row yet, so both wait");

        let mut original = message(1);
        original.content = "original".into();
        apply(&mut db, &mut held, DbOp::Insert(vec![original, message(2)])).unwrap();

        assert!(held.is_empty());
        let stored = db.channel_messages("c", None).unwrap();
        let content = |id: &str| -> String {
            let row = stored.iter().find(|m| m.msg_id == id).unwrap();
            row.content.clone()
        };
        assert_eq!(content("1"), "edited", "the edit is not lost");
        assert!(
            content("2").ends_with("[deleted]"),
            "the delete is not lost"
        );
    }

    #[test]
    fn changes_to_messages_that_never_arrive_are_capped() {
        let mut db = Db::open_in_memory().unwrap();
        let mut held = VecDeque::new();
        for id in 0..=MAX_HELD_CHANGES {
            let op = DbOp::Change {
                msg_id: id.to_string(),
                change: Change::Delete,
            };
            apply(&mut db, &mut held, op).unwrap();
        }
        assert_eq!(held.len(), MAX_HELD_CHANGES);
        assert_eq!(held.front().unwrap().0, "1", "the oldest is dropped");
    }

    /// The ops the listeners queue across a reconnect that could not resume:
    /// a message of the old session, the new session's READY, and a live
    /// message of the new session.
    fn reconnect_ops() -> mpsc::UnboundedReceiver<DbOp> {
        let (tx, rx) = mpsc::unbounded_channel();
        let ops = [
            DbOp::Insert(vec![message(1)]),
            DbOp::Resync,
            DbOp::Insert(vec![message(5)]),
        ];
        for op in ops {
            tx.send(op).expect("the receiver is alive");
        }
        rx
    }

    fn stored_ids(db: &Db) -> Vec<String> {
        let mut stored = ids(&db.channel_messages("c", None).unwrap());
        stored.sort_by_key(|id| id.parse::<u64>().unwrap());
        stored
    }

    #[tokio::test]
    async fn a_new_session_fetches_the_outage_before_storing_live_messages() {
        let mut db = Db::open_in_memory().unwrap();
        let mut cursors = Vec::new();
        write_ops(&mut db, &mut reconnect_ops(), "c", 20, |cursor| {
            cursors.push(cursor);
            async { Ok(page(2..5, false)) }
        })
        .await
        .unwrap();
        assert_eq!(
            cursors,
            ["1"],
            "the catch-up starts after the last message stored before the outage"
        );
        assert_eq!(stored_ids(&db), ["1", "2", "3", "4", "5"]);
    }

    #[tokio::test]
    async fn a_failed_catch_up_stops_archiving() {
        let mut db = Db::open_in_memory().unwrap();
        let result = write_ops(&mut db, &mut reconnect_ops(), "c", 20, |_| async {
            Err(anyhow!("network down"))
        })
        .await;
        assert!(result.is_err(), "the failure ends the writer");
        assert_eq!(
            stored_ids(&db),
            ["1"],
            "storing the live message would move the sync cursor past the outage"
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
