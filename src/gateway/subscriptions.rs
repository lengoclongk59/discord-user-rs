//! Guild subscriptions: what a user session asks Discord to push for a guild
//! beyond what every session gets, sent with op 37 or op 14.
//!
//! Discord forgets them when a session ends, so the gateway keeps the ones
//! the caller wants and sends them again on every new session (READY). A
//! RESUME keeps the session, and with it what was already sent.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use futures::SinkExt;
use serde_json::{json, Map, Value};
use tokio::sync::RwLock;
use tokio_tungstenite::tungstenite::protocol::Message as WsMessage;

use super::{Opcode, WsWriter};
use crate::error::{DiscordError, Result};

/// How many channels one guild's subscription may name. Discord closes the
/// connection with 4002 (decode error) on a sixth.
const MAX_SUBSCRIBED_CHANNELS: usize = 5;

/// How many list indexes one member-list range may cover: `[0, 99]`.
const MAX_MEMBER_LIST_RANGE: u32 = 100;

/// How long a written subscription stays the suspect of a 4002, which names
/// no frame: no other subscription goes out before it has passed, and a 4002
/// after it blames none. The recorded client waits as long between its
/// subscriptions, for the same reason.
// shortcut: a 4002 slower than this is blamed on the next subscription, if
// one went out meanwhile; prove each frame with a heartbeat ACK if that shows
// up.
pub(super) const SUBSCRIPTION_GAP: Duration = Duration::from_millis(1_500);

/// What a user session subscribes to in one guild. Send it with
/// [`Gateway::subscribe_guild`](super::Gateway::subscribe_guild) (op 37) or
/// [`Gateway::request_lazy_guild`](super::Gateway::request_lazy_guild)
/// (op 14).
///
/// Ids are sent as strings and ranges as `[[start, end]]` pairs, the shapes
/// the web client sends; Discord answers any other shape by closing the
/// connection with 4002.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GuildSubscription {
    /// TYPING_START for every channel of the guild. A user session gets no
    /// guild typing without it.
    pub typing: bool,
    /// Thread events of the guild's channels, THREAD_LIST_SYNC among them.
    pub threads: bool,
    /// The web client's `activities` flag.
    pub activities: bool,
    /// The web client's `member_updates` flag. Op 37 only: op 14 has no such
    /// field.
    pub member_updates: bool,
    /// Per channel id, the member-list index ranges `[start, end]` to receive
    /// as GUILD_MEMBER_LIST_UPDATE pages: at most 5 channels, and ranges
    /// ascending, non-overlapping and each at most 100 wide (`[0, 99]`). A
    /// thread named here gets no reply; name it in `thread_member_lists`.
    pub channels: BTreeMap<u64, Vec<[u32; 2]>>,
    /// Threads whose members to receive as THREAD_MEMBER_LIST_UPDATE.
    pub thread_member_lists: Vec<u64>,
}

impl GuildSubscription {
    /// Check what Discord enforces by closing the connection.
    pub(super) fn validate(&self) -> Result<()> {
        let invalid = |why: String| Err(DiscordError::InvalidRequest(why));
        if self.channels.len() > MAX_SUBSCRIBED_CHANNELS {
            return invalid(format!(
                "a guild subscription names at most {MAX_SUBSCRIBED_CHANNELS} channels, not {}",
                self.channels.len()
            ));
        }
        for (channel_id, ranges) in &self.channels {
            let mut previous_end: Option<u32> = None;
            for &[start, end] in ranges {
                if end < start
                    || end - start >= MAX_MEMBER_LIST_RANGE
                    || previous_end.is_some_and(|previous| start <= previous)
                {
                    return invalid(format!(
                        "channel {channel_id}: member-list ranges must be ascending, \
                         non-overlapping and at most {MAX_MEMBER_LIST_RANGE} wide, got {ranges:?}"
                    ));
                }
                previous_end = Some(end);
            }
        }
        Ok(())
    }

    /// The op-37 frame subscribing `guild_id`. `typing`, `threads` and
    /// `activities` always go out, the shape Discord was seen to accept; the
    /// other fields only when set.
    pub(super) fn bulk_frame(&self, guild_id: u64) -> String {
        let mut guild = json!({
            "typing": self.typing,
            "threads": self.threads,
            "activities": self.activities,
        });
        if self.member_updates {
            guild["member_updates"] = Value::Bool(true);
        }
        if !self.channels.is_empty() {
            guild["channels"] = self.channels_json();
        }
        if !self.thread_member_lists.is_empty() {
            guild["thread_member_lists"] = self.thread_ids_json();
        }
        json!({
            "op": Opcode::GuildSubscriptionsBulk as u8,
            "d": { "subscriptions": { guild_id.to_string(): guild } },
        })
        .to_string()
    }

    /// The op-14 frame for `guild_id`, every field present: the shape
    /// Discord was seen to accept.
    pub(super) fn lazy_frame(&self, guild_id: u64) -> String {
        json!({
            "op": Opcode::LazyRequest as u8,
            "d": {
                "guild_id": guild_id.to_string(),
                "typing": self.typing,
                "threads": self.threads,
                "activities": self.activities,
                "members": [],
                "channels": self.channels_json(),
                "thread_member_lists": self.thread_ids_json(),
            },
        })
        .to_string()
    }

    fn channels_json(&self) -> Value {
        let channels: Map<String, Value> = self
            .channels
            .iter()
            .map(|(id, ranges)| (id.to_string(), json!(ranges)))
            .collect();
        Value::Object(channels)
    }

    fn thread_ids_json(&self) -> Value {
        self.thread_member_lists
            .iter()
            .map(|id| Value::String(id.to_string()))
            .collect()
    }
}

/// One kept subscription: a guild has at most one per opcode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(super) struct SubscriptionKey {
    pub(super) guild_id: u64,
    pub(super) op: u8,
}

/// The subscriptions the caller wants, shared by the gateway and its
/// supervisor.
#[derive(Debug, Default)]
pub(super) struct SubscriptionSlot {
    /// The frame of every kept subscription.
    desired: BTreeMap<SubscriptionKey, String>,
    /// Kept subscriptions not yet written on the current session.
    unsent: BTreeSet<SubscriptionKey>,
    /// The subscription a 4002 is blamed on: written last on the current
    /// connection, with no frame of the caller's after it.
    last_sent: Option<SubscriptionKey>,
    /// When a subscription or a frame of the caller's was last written on the
    /// current connection.
    last_write: Option<Instant>,
}

impl SubscriptionSlot {
    /// The same subscriptions, for a supervisor that has sent none of them.
    pub(super) fn carried_over(&self) -> Self {
        Self {
            desired: self.desired.clone(),
            unsent: self.desired.keys().copied().collect(),
            last_sent: None,
            last_write: None,
        }
    }

    /// Keep `frame` as the subscription `key`, replacing an earlier one.
    pub(super) fn insert(&mut self, key: SubscriptionKey, frame: String) {
        self.desired.insert(key, frame);
        self.unsent.insert(key);
    }

    /// Forget both subscriptions of `guild_id`. Returns whether there was
    /// one.
    pub(super) fn remove_guild(&mut self, guild_id: u64) -> bool {
        let before = self.desired.len();
        self.desired.retain(|key, _| key.guild_id != guild_id);
        self.unsent.retain(|key| key.guild_id != guild_id);
        self.desired.len() != before
    }

    /// READY opened a session, which holds no subscription yet.
    pub(super) fn session_started(&mut self) {
        self.unsent = self.desired.keys().copied().collect();
    }

    /// The connection ended: a later close is not about what it sent.
    pub(super) fn connection_ended(&mut self) {
        self.last_sent = None;
        self.last_write = None;
    }

    /// A frame of the caller's (a presence, a voice state, a raw frame...)
    /// was written at `now`. A 4002 after it may be its fault, so it clears
    /// the blame, and the next subscription waits out the gap after it.
    pub(super) fn other_frame_written(&mut self, now: Instant) {
        self.last_sent = None;
        self.last_write = Some(now);
    }

    /// The connection closed with 4002 (decode error) at `now`. A 4002 names
    /// no frame, so it is blamed on the subscription written last, when that
    /// was the last frame of the caller's and the close came within
    /// [`SUBSCRIPTION_GAP`]. Forget that subscription, so that no later
    /// session sends it again into the same close, and return it.
    pub(super) fn drop_rejected(&mut self, now: Instant) -> Option<SubscriptionKey> {
        let written = self.last_write?;
        let key = self.last_sent.take()?;
        if now.saturating_duration_since(written) > SUBSCRIPTION_GAP {
            return None;
        }
        self.desired.remove(&key);
        self.unsent.remove(&key);
        Some(key)
    }

    /// When the next unsent subscription may go out, or `None` when none
    /// is unsent.
    pub(super) fn next_send_at(&self, now: Instant) -> Option<Instant> {
        if self.unsent.is_empty() {
            return None;
        }
        Some(self.last_write.map_or(now, |at| at + SUBSCRIPTION_GAP))
    }

    pub(super) fn is_unsent(&self, key: SubscriptionKey) -> bool {
        self.unsent.contains(&key)
    }

    /// The next unsent subscription, unless the gap after the last write
    /// has not passed at `now`. Starts the next gap.
    fn next_unsent(&mut self, now: Instant) -> Option<(SubscriptionKey, String)> {
        if self
            .last_write
            .is_some_and(|at| now < at + SUBSCRIPTION_GAP)
        {
            return None;
        }
        while let Some(key) = self.unsent.pop_first() {
            // A failed write marks its key unsent again, even when the caller
            // forgot the subscription meanwhile.
            if let Some(frame) = self.desired.get(&key) {
                // Set before the write, so a failed one is retried a gap later.
                self.last_write = Some(now);
                return Some((key, frame.clone()));
            }
        }
        None
    }
}

pub(super) fn lock(slot: &Mutex<SubscriptionSlot>) -> MutexGuard<'_, SubscriptionSlot> {
    // Nothing panics while holding the lock: it only edits collections.
    slot.lock()
        .expect("the subscription lock is never poisoned")
}

/// Write the next unsent subscription to the socket, unless the
/// [`SUBSCRIPTION_GAP`] after the last write has not passed: one at a time,
/// so that a 4002 points at one frame. The caller checks that the connection
/// is live: a subscription before IDENTIFY gets the connection closed (4003).
// shortcut: one frame per subscription; batch the op-37 ones if a caller
// keeps so many that the gaps delay the last one too long.
pub(super) async fn flush(
    writer: &RwLock<Option<WsWriter>>,
    slot: &Mutex<SubscriptionSlot>,
) -> Result<()> {
    let mut writer = writer.write().await;
    let Some(w) = writer.as_mut() else {
        return Err(DiscordError::GatewayConnection("not connected".to_string()));
    };
    let Some((key, frame)) = lock(slot).next_unsent(Instant::now()) else {
        return Ok(());
    };
    if let Err(e) = w.send(WsMessage::Text(frame.into())).await {
        lock(slot).unsent.insert(key);
        return Err(e.into());
    }
    let mut slot = lock(slot);
    slot.last_sent = Some(key);
    slot.last_write = Some(Instant::now());
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn frame(text: &str) -> Value {
        serde_json::from_str(text).unwrap()
    }

    #[test]
    fn frames_have_the_shapes_discord_was_seen_to_accept() {
        let typing = GuildSubscription {
            typing: true,
            threads: true,
            activities: true,
            ..GuildSubscription::default()
        };
        assert_eq!(
            frame(&typing.bulk_frame(1)),
            json!({ "op": 37, "d": { "subscriptions": {
                "1": { "typing": true, "threads": true, "activities": true }
            } } })
        );
        let lists = GuildSubscription {
            channels: BTreeMap::from([(2, vec![[0, 99], [100, 199]])]),
            thread_member_lists: vec![3],
            ..GuildSubscription::default()
        };
        assert_eq!(
            frame(&lists.lazy_frame(1)),
            json!({ "op": 14, "d": {
                "guild_id": "1", "typing": false, "threads": false, "activities": false,
                "members": [], "channels": { "2": [[0, 99], [100, 199]] },
                "thread_member_lists": ["3"]
            } })
        );
        assert_eq!(
            frame(&lists.bulk_frame(1))["d"]["subscriptions"]["1"]["channels"],
            json!({ "2": [[0, 99], [100, 199]] })
        );
    }

    #[test]
    fn validate_rejects_what_discord_closes_the_connection_over() {
        let ranges = |ranges: Vec<[u32; 2]>| GuildSubscription {
            channels: BTreeMap::from([(2, ranges)]),
            ..GuildSubscription::default()
        };
        assert!(ranges(vec![[0, 99], [100, 199]]).validate().is_ok());
        for bad in [
            vec![[0, 100]],
            vec![[5, 4]],
            vec![[100, 199], [0, 99]],
            vec![[0, 99], [99, 150]],
        ] {
            assert!(
                matches!(
                    ranges(bad.clone()).validate(),
                    Err(DiscordError::InvalidRequest(_))
                ),
                "{bad:?} must be rejected before it reaches Discord"
            );
        }
        let six = GuildSubscription {
            channels: (1..=6).map(|id| (id, vec![[0, 99]])).collect(),
            ..GuildSubscription::default()
        };
        assert!(six.validate().is_err(), "a sixth channel is a 4002");
    }

    #[test]
    fn subscriptions_go_out_a_gap_apart_and_a_4002_blames_only_a_fresh_last_one() {
        let key = |guild_id, op| SubscriptionKey { guild_id, op };
        // What `flush` does when the write succeeds.
        let send = |slot: &mut SubscriptionSlot, now: Instant| {
            let (key, _) = slot.next_unsent(now)?;
            slot.last_sent = Some(key);
            slot.last_write = Some(now);
            Some(key)
        };
        let gap = SUBSCRIPTION_GAP;
        let t0 = Instant::now();
        let mut slot = SubscriptionSlot::default();
        slot.insert(key(1, 37), "a".to_string());
        slot.insert(key(1, 14), "b".to_string());

        assert_eq!(send(&mut slot, t0), Some(key(1, 14)));
        assert_eq!(
            send(&mut slot, t0 + gap / 2),
            None,
            "the next waits out the gap"
        );
        assert_eq!(slot.next_send_at(t0), Some(t0 + gap));
        assert_eq!(
            slot.drop_rejected(t0 + gap / 2),
            Some(key(1, 14)),
            "the only frame written in the gap"
        );
        assert_eq!(
            slot.drop_rejected(t0 + gap / 2),
            None,
            "one frame is blamed once"
        );

        assert_eq!(send(&mut slot, t0 + gap), Some(key(1, 37)));
        assert_eq!(slot.next_send_at(t0), None, "nothing left to send");
        assert_eq!(
            slot.drop_rejected(t0 + gap * 3),
            None,
            "a subscription the gap passed over was accepted"
        );

        let t1 = t0 + gap * 4;
        slot.session_started();
        assert_eq!(send(&mut slot, t1), Some(key(1, 37)));
        slot.other_frame_written(t1 + gap / 4);
        assert_eq!(
            slot.drop_rejected(t1 + gap / 2),
            None,
            "a frame of the caller's written after it may be the cause"
        );

        slot.session_started();
        assert_eq!(
            send(&mut slot, t1 + gap),
            None,
            "the caller's frame starts a gap too"
        );
        assert_eq!(send(&mut slot, t1 + gap * 2), Some(key(1, 37)));
        slot.connection_ended();
        assert_eq!(
            slot.drop_rejected(t1 + gap * 2),
            None,
            "a frame of an earlier connection is not blamed"
        );
        assert!(slot.remove_guild(1));
        assert!(!slot.remove_guild(1));
    }
}
