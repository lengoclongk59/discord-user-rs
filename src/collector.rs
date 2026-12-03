//! Stream-based event collectors.
//!
//! Collectors let you await one or more gateway events that match a set of
//! filter criteria, with an optional timeout.  Each collector registers an
//! `EventEmitter` listener that forwards matching events over an mpsc channel;
//! the public API exposes that channel via `CollectorStream`. The listener
//! runs in dispatch order and the channel is unbounded, so a collector yields
//! every match in gateway order; matches wait in memory until read. The
//! timeout only runs while [`CollectorStream::next`] waits, so a collector
//! nobody reads, with a timeout or without, keeps every later match in
//! memory until it is dropped: drop a collector once done with it.
//!
//! The `EventSubscription` returned by `on_event` is stored inside
//! `CollectorStream` — the listener is automatically removed when the stream
//! is dropped.
//!
//! # Example — await the next matching message
//! ```no_run
//! use discord_user::collector::MessageCollector;
//! use discord_user::DiscordContext;
//! use std::time::Duration;
//!
//! # async fn example(user: &discord_user::DiscordUser) {
//! let mut col = MessageCollector::new()
//!     .author_id("123456789")
//!     .channel_id("987654321")
//!     .timeout(Duration::from_secs(30))
//!     .build(user.events().clone())
//!     .await;
//!
//! if let Some(msg) = col.next().await {
//!     println!("Got: {}", msg["content"]);
//! }
//! # }
//! ```

use std::sync::Arc;
use std::time::Duration;

use futures::Stream;
use serde_json::{json, Value};
use tokio::sync::mpsc;

use crate::events::{EventEmitter, EventSubscription};

// ── MessageCollector ─────────────────────────────────────────────────────────

/// Collects `MESSAGE_CREATE` events that match optional filters.
#[derive(Default)]
pub struct MessageCollector {
    author_id: Option<String>,
    channel_id: Option<String>,
    guild_id: Option<String>,
    timeout: Option<Duration>,
}

impl MessageCollector {
    /// Create a new `MessageCollector` with no filters.
    pub fn new() -> Self {
        Self::default()
    }

    /// Only yield messages from this author (user ID string).
    pub fn author_id(mut self, id: impl Into<String>) -> Self {
        self.author_id = Some(id.into());
        self
    }

    /// Only yield messages sent in this channel.
    pub fn channel_id(mut self, id: impl Into<String>) -> Self {
        self.channel_id = Some(id.into());
        self
    }

    /// Only yield messages from this guild.
    pub fn guild_id(mut self, id: impl Into<String>) -> Self {
        self.guild_id = Some(id.into());
        self
    }

    /// Stop yielding after this duration elapses without a new match.
    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// Register the listener on `events` and return a `CollectorStream`.
    ///
    /// The `EventEmitter` must be cloned from the context before passing
    /// (e.g. `ctx.events().clone()`).
    pub async fn build(self, events: EventEmitter) -> CollectorStream {
        let (tx, rx) = mpsc::unbounded_channel::<Value>();
        let author_id = self.author_id;
        let channel_id = self.channel_id;
        let guild_id = self.guild_id;
        let timeout = self.timeout;

        let subscription = events.on_event_inline("MESSAGE_CREATE", move |ev| {
            let data = &ev.data;
            let a_ok = author_id
                .as_deref()
                .map(|id| data["author"]["id"].as_str() == Some(id))
                .unwrap_or(true);
            let c_ok = channel_id
                .as_deref()
                .map(|id| data["channel_id"].as_str() == Some(id))
                .unwrap_or(true);
            let g_ok = guild_id
                .as_deref()
                .map(|id| data["guild_id"].as_str() == Some(id))
                .unwrap_or(true);
            if a_ok && c_ok && g_ok {
                let _ = tx.send(ev.data.clone());
            }
        });

        CollectorStream {
            rx,
            timeout,
            _subscriptions: vec![subscription],
        }
    }
}

// ── ReactionCollector ────────────────────────────────────────────────────────

/// Collects added reactions that match optional filters.
///
/// Yields each `MESSAGE_REACTION_ADD` payload, and each reaction of a
/// `MESSAGE_REACTION_ADD_MANY` batch (one per user and emoji) in the same
/// shape, without `member` and `burst`. With the default capabilities,
/// Discord batches reactions added in quick succession that way.
#[derive(Default)]
pub struct ReactionCollector {
    user_id: Option<String>,
    channel_id: Option<String>,
    message_id: Option<String>,
    timeout: Option<Duration>,
}

impl ReactionCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn user_id(mut self, id: impl Into<String>) -> Self {
        self.user_id = Some(id.into());
        self
    }

    pub fn channel_id(mut self, id: impl Into<String>) -> Self {
        self.channel_id = Some(id.into());
        self
    }

    pub fn message_id(mut self, id: impl Into<String>) -> Self {
        self.message_id = Some(id.into());
        self
    }

    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    /// Register the listener and return a `CollectorStream`.
    pub async fn build(self, events: EventEmitter) -> CollectorStream {
        let (tx, rx) = mpsc::unbounded_channel::<Value>();
        let Self {
            user_id,
            channel_id,
            message_id,
            timeout,
        } = self;
        let wanted = Arc::new(move |data: &Value| {
            let field_is = |key: &str, want: &Option<String>| {
                want.as_deref()
                    .is_none_or(|id| data[key].as_str() == Some(id))
            };
            field_is("user_id", &user_id)
                && field_is("channel_id", &channel_id)
                && field_is("message_id", &message_id)
        });

        let (single_tx, single_wanted) = (tx.clone(), Arc::clone(&wanted));
        let single = events.on_event_inline("MESSAGE_REACTION_ADD", move |ev| {
            if single_wanted(&ev.data) {
                let _ = single_tx.send(ev.data.clone());
            }
        });
        let batched = events.on_event_inline("MESSAGE_REACTION_ADD_MANY", move |ev| {
            for reaction in debounced_reactions(&ev.data) {
                if wanted(&reaction) {
                    let _ = tx.send(reaction);
                }
            }
        });

        CollectorStream {
            rx,
            timeout,
            _subscriptions: vec![single, batched],
        }
    }
}

/// The reactions of a `MESSAGE_REACTION_ADD_MANY` batch, one per user and
/// emoji, shaped like `MESSAGE_REACTION_ADD` payloads.
fn debounced_reactions(batch: &Value) -> Vec<Value> {
    let mut reactions = Vec::new();
    let batched = batch["reactions"].as_array().into_iter().flatten();
    for reaction in batched {
        let users = reaction["users"].as_array().into_iter().flatten();
        for user_id in users {
            let mut single = json!({
                "user_id": user_id,
                "channel_id": batch["channel_id"],
                "message_id": batch["message_id"],
                "emoji": reaction["emoji"],
            });
            if let Some(guild_id) = batch.get("guild_id") {
                single["guild_id"] = guild_id.clone();
            }
            reactions.push(single);
        }
    }
    reactions
}

// ── ComponentInteractionCollector ────────────────────────────────────────────

/// Collects `INTERACTION_CREATE` events for component interactions (buttons,
/// selects) that match optional filters.
#[derive(Default)]
pub struct ComponentInteractionCollector {
    user_id: Option<String>,
    channel_id: Option<String>,
    message_id: Option<String>,
    custom_ids: Vec<String>,
    timeout: Option<Duration>,
}

impl ComponentInteractionCollector {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn user_id(mut self, id: impl Into<String>) -> Self {
        self.user_id = Some(id.into());
        self
    }

    pub fn channel_id(mut self, id: impl Into<String>) -> Self {
        self.channel_id = Some(id.into());
        self
    }

    pub fn message_id(mut self, id: impl Into<String>) -> Self {
        self.message_id = Some(id.into());
        self
    }

    /// Only yield interactions where `data.custom_id` is one of these values.
    pub fn custom_id(mut self, id: impl Into<String>) -> Self {
        self.custom_ids.push(id.into());
        self
    }

    pub fn timeout(mut self, d: Duration) -> Self {
        self.timeout = Some(d);
        self
    }

    pub async fn build(self, events: EventEmitter) -> CollectorStream {
        let (tx, rx) = mpsc::unbounded_channel::<Value>();
        let user_id = self.user_id;
        let channel_id = self.channel_id;
        let message_id = self.message_id;
        let custom_ids = self.custom_ids;
        let timeout = self.timeout;

        let subscription = events.on_event_inline("INTERACTION_CREATE", move |ev| {
            let data = &ev.data;
            // MESSAGE_COMPONENT (3) covers buttons and every select menu;
            // 5 is MODAL_SUBMIT.
            if data["type"].as_u64() != Some(3) {
                return;
            }
            let u_ok = user_id
                .as_deref()
                .map(|id| {
                    data["user"]["id"].as_str() == Some(id)
                        || data["member"]["user"]["id"].as_str() == Some(id)
                })
                .unwrap_or(true);
            let c_ok = channel_id
                .as_deref()
                .map(|id| data["channel_id"].as_str() == Some(id))
                .unwrap_or(true);
            let m_ok = message_id
                .as_deref()
                .map(|id| data["message"]["id"].as_str() == Some(id))
                .unwrap_or(true);
            let cid_ok = if custom_ids.is_empty() {
                true
            } else {
                data["data"]["custom_id"]
                    .as_str()
                    .map(|cid| custom_ids.iter().any(|c| c == cid))
                    .unwrap_or(false)
            };
            if u_ok && c_ok && m_ok && cid_ok {
                let _ = tx.send(ev.data.clone());
            }
        });

        CollectorStream {
            rx,
            timeout,
            _subscriptions: vec![subscription],
        }
    }
}

// ── CollectorStream
// ───────────────────────────────────────────────────────────

/// The output of any collector's `build()` call.
///
/// Use [`next`](CollectorStream::next) to await single items or
/// [`into_stream`](CollectorStream::into_stream) to drive it as a `Stream`.
///
/// The underlying event listener lives as long as this struct does — dropping
/// `CollectorStream` unsubscribes the listener automatically. Until then,
/// every match it has not yielded yet is kept in memory.
pub struct CollectorStream {
    rx: mpsc::UnboundedReceiver<Value>,
    timeout: Option<Duration>,
    _subscriptions: Vec<EventSubscription>,
}

impl CollectorStream {
    /// Await the next matching event.
    ///
    /// Returns `None` when the timeout elapses or the sender is closed.
    pub async fn next(&mut self) -> Option<Value> {
        match self.timeout {
            Some(d) => tokio::time::timeout(d, self.rx.recv()).await.ok().flatten(),
            None => self.rx.recv().await,
        }
    }

    /// Convert into a `Stream` that yields all matching events until timeout.
    pub fn into_stream(mut self) -> impl Stream<Item = Value> {
        async_stream::stream! {
            while let Some(v) = self.next().await {
                yield v;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::events::EventEmitter;

    #[tokio::test]
    async fn message_collector_filters_author() {
        let emitter = EventEmitter::new();
        let mut col = MessageCollector::new()
            .author_id("user_a")
            .timeout(Duration::from_millis(100))
            .build(emitter.clone())
            .await;

        // Emit a non-matching message (different author)
        emitter
            .dispatch(crate::events::DispatchEvent::new(
                "MESSAGE_CREATE".to_string(),
                serde_json::json!({ "author": { "id": "user_b" }, "channel_id": "c1", "content": "no" }),
            ))
            .await;

        // Emit a matching message
        emitter
            .dispatch(crate::events::DispatchEvent::new(
                "MESSAGE_CREATE".to_string(),
                serde_json::json!({ "author": { "id": "user_a" }, "channel_id": "c1", "content": "yes" }),
            ))
            .await;

        // Allow spawned event handler tasks to run
        tokio::task::yield_now().await;
        tokio::task::yield_now().await;

        let received = col.next().await;
        assert!(received.is_some());
        assert_eq!(received.unwrap()["content"], "yes");
    }

    #[tokio::test]
    async fn collector_stream_times_out() {
        let emitter = EventEmitter::new();
        let mut col = MessageCollector::new()
            .timeout(Duration::from_millis(10))
            .build(emitter.clone())
            .await;

        // No events dispatched — should time out
        let result = col.next().await;
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn collectors_keep_every_event_in_order() {
        let emitter = EventEmitter::new();
        let mut col = MessageCollector::new()
            .timeout(Duration::from_millis(100))
            .build(emitter.clone())
            .await;
        // More than the 64 the channel used to hold.
        for i in 0..200 {
            emitter
                .dispatch(crate::events::DispatchEvent::new(
                    "MESSAGE_CREATE".to_string(),
                    serde_json::json!({ "content": i }),
                ))
                .await;
        }
        for i in 0..200 {
            let msg = col.next().await.expect("no event is dropped");
            assert_eq!(msg["content"], i, "events come out in dispatch order");
        }
    }

    #[tokio::test]
    async fn reaction_collector_yields_debounced_reactions_one_by_one() {
        let emitter = EventEmitter::new();
        let mut col = ReactionCollector::new()
            .message_id("1")
            .timeout(Duration::from_millis(50))
            .build(emitter.clone())
            .await;
        emitter
            .dispatch(crate::events::DispatchEvent::new(
                "MESSAGE_REACTION_ADD".to_string(),
                serde_json::json!({
                    "user_id": "6", "channel_id": "9", "message_id": "1",
                    "emoji": { "id": null, "name": "👍" }
                }),
            ))
            .await;
        for message_id in ["2", "1"] {
            emitter
                .dispatch(crate::events::DispatchEvent::new(
                    "MESSAGE_REACTION_ADD_MANY".to_string(),
                    serde_json::json!({
                        "channel_id": "9", "message_id": message_id, "guild_id": "g",
                        "reactions": [
                            { "users": ["7", "8"], "emoji": { "id": null, "name": "👍" } },
                            { "users": ["9"], "emoji": { "id": "5", "name": "party" } }
                        ]
                    }),
                ))
                .await;
        }
        let mut seen = Vec::new();
        while let Some(reaction) = col.next().await {
            seen.push((
                reaction["user_id"].as_str().unwrap_or_default().to_string(),
                reaction["emoji"]["name"]
                    .as_str()
                    .unwrap_or_default()
                    .to_string(),
                reaction["guild_id"].clone(),
            ));
        }
        let expected = [("6", "👍"), ("7", "👍"), ("8", "👍"), ("9", "party")];
        assert_eq!(
            seen.iter()
                .map(|(user, emoji, _)| (user.as_str(), emoji.as_str()))
                .collect::<Vec<_>>(),
            expected,
            "the batch for message 2 is filtered out; message 1's comes in order"
        );
        assert_eq!(seen[1].2, "g", "a batched reaction keeps the guild id");
    }

    #[tokio::test]
    async fn component_collector_skips_modal_submits() {
        let emitter = EventEmitter::new();
        let mut col = ComponentInteractionCollector::new()
            .custom_id("confirm")
            .timeout(Duration::from_millis(50))
            .build(emitter.clone())
            .await;
        for interaction_type in [5, 3] {
            emitter
                .dispatch(crate::events::DispatchEvent::new(
                    "INTERACTION_CREATE".to_string(),
                    serde_json::json!({ "type": interaction_type, "data": { "custom_id": "confirm" } }),
                ))
                .await;
        }
        let first = col.next().await.expect("the button click");
        assert_eq!(first["type"], 3);
        assert!(
            col.next().await.is_none(),
            "a MODAL_SUBMIT (5) is not a component interaction"
        );
    }
}
