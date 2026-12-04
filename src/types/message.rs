//! Discord message types

use serde::{Deserialize, Serialize};

use super::{
    ChannelId, ChannelType, GuildId, Member, MessageFlags, MessageId, MessageType, User, UserId,
};

/// Discord message
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Message {
    pub id: String,
    pub channel_id: String,
    /// The type of the channel the message is in, so a thread's message is
    /// known as one. Gateway messages carry it; REST responses do not.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_type: Option<ChannelType>,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub author: User,
    #[serde(default)]
    pub member: Option<Member>,
    pub content: String,
    pub timestamp: String,
    #[serde(default)]
    pub edited_timestamp: Option<String>,
    #[serde(default)]
    pub tts: bool,
    #[serde(default)]
    pub mention_everyone: bool,
    #[serde(default)]
    pub mentions: Vec<User>,
    #[serde(default)]
    pub mention_roles: Vec<String>,
    #[serde(default)]
    pub attachments: Vec<Attachment>,
    #[serde(default)]
    pub embeds: Vec<Embed>,
    #[serde(default)]
    pub reactions: Vec<Reaction>,
    #[serde(default)]
    pub nonce: Option<serde_json::Value>,
    #[serde(default)]
    pub pinned: bool,
    #[serde(default)]
    pub webhook_id: Option<String>,
    #[serde(default, rename = "type")]
    pub message_type: MessageType,
    #[serde(default)]
    pub flags: MessageFlags,
    #[serde(default)]
    pub referenced_message: Option<Box<Message>>,
    /// Source of a reply, forward, pin notice, crosspost or thread starter.
    /// It stays set when the replied-to message is deleted and
    /// `referenced_message` is `None`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_reference: Option<MessageReference>,
    #[serde(default)]
    pub components: Vec<serde_json::Value>,
    /// Attached poll, if this message contains one.
    #[serde(default)]
    pub poll: Option<Poll>,
    /// Channels specifically mentioned in this message (only crossposted
    /// messages currently populate this).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention_channels: Option<Vec<ChannelMention>>,
    /// Rich Presence-related activity attached to the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<MessageActivity>,
    /// Application object for Rich Presence-related messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application: Option<serde_json::Value>,
    /// If the message is an Interaction or application-owned webhook, this is
    /// the id of the application.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub application_id: Option<String>,
    /// Metadata about the interaction that produced this message (preferred
    /// over the deprecated `interaction` field).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interaction_metadata: Option<serde_json::Value>,
    /// Snapshot of the thread that was started from this message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thread: Option<serde_json::Value>,
    /// Sticker items sent with the message.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker_items: Option<Vec<StickerItem>>,
    /// **Deprecated** full sticker objects (still returned in some payloads).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stickers: Option<Vec<serde_json::Value>>,
    /// Approximate position of this message within a thread.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// Data attached to ROLE_SUBSCRIPTION_PURCHASE messages.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub role_subscription_data: Option<RoleSubscriptionData>,
    /// Resolved data for users/members/channels/roles referenced in this
    /// message (interaction context).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<serde_json::Value>,
    /// Information about a call started in this message (DM/Group DM).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub call: Option<MessageCall>,
    /// Forwarded message snapshots (immutable copies of the source).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message_snapshots: Option<Vec<MessageSnapshot>>,
}

impl Message {
    /// Typed accessor for the message's channel ID.
    pub fn channel_id_typed(&self) -> Option<ChannelId> {
        self.channel_id.parse().ok()
    }

    /// Typed accessor for the message author's user ID.
    pub fn author_id(&self) -> Option<UserId> {
        self.author.id.parse().ok()
    }

    /// Typed accessor for the guild ID (None for DMs).
    pub fn guild_id_typed(&self) -> Option<GuildId> {
        self.guild_id.as_deref()?.parse().ok()
    }

    /// Typed accessor for the message's own ID.
    pub fn message_id(&self) -> Option<MessageId> {
        self.id.parse().ok()
    }

    /// Create a `MessageReference` pointing to this message, suitable for use
    /// as a reply in [`SendMessageRequest`].
    pub fn as_reference(&self) -> MessageReference {
        MessageReference {
            reference_type: None,
            message_id: Some(self.id.clone()),
            channel_id: Some(self.channel_id.clone()),
            guild_id: self.guild_id.clone(),
        }
    }

    /// Create a [`SendMessageRequest`]-compatible reply builder pre-filled with
    /// a message reference pointing to this message.
    pub fn reply_builder<'a>(&self, content: &'a str) -> crate::types::SendMessageRequest<'a> {
        crate::types::SendMessageRequest {
            content,
            tts: false,
            flags: 0,
            message_reference: Some(self.as_reference()),
            nonce: None,
            mobile_network_type: None,
        }
    }

    /// Whether the message is pinned in its channel.
    ///
    /// Mirrors serenity's `Message::pinned`.
    pub fn is_pinned(&self) -> bool {
        self.pinned
    }

    /// Whether this is a text-to-speech message.
    pub fn is_tts(&self) -> bool {
        self.tts
    }

    /// Whether the message is a system message (join notification, boost, pin,
    /// etc.) rather than a user-authored message.
    ///
    /// Mirrors serenity's `Message::is_system()`.
    pub fn is_system(&self) -> bool {
        !matches!(
            self.message_type,
            MessageType::Default
                | MessageType::Reply
                | MessageType::ChatInputCommand
                | MessageType::ContextMenuCommand
        )
    }

    /// Whether this is an ephemeral message visible only to the target user.
    ///
    /// Mirrors serenity's `Message::flags` check for `EPHEMERAL`.
    pub fn is_ephemeral(&self) -> bool {
        self.flags.contains(MessageFlags::EPHEMERAL)
    }

    /// Whether the message @mentions @everyone or @here.
    pub fn mentions_everyone(&self) -> bool {
        self.mention_everyone
    }

    /// Whether the message content mentions a specific user by their ID.
    ///
    /// Checks the `mentions` array (populated by Discord when content contains
    /// `<@user_id>`).  Mirrors serenity's `Message::mentions_user()`.
    pub fn mentions_user_id(&self, user_id: &str) -> bool {
        self.mentions.iter().any(|u| u.id == user_id)
    }

    /// Whether this message is a reply to another message.
    ///
    /// Decided by the type alone: a thread starter, a thread-created notice,
    /// a pin notice, a crosspost and a forward carry `message_reference` too,
    /// and a reply to a deleted message has no `referenced_message`. A
    /// reply's `message_reference` names the replied-to message even then.
    pub fn is_reply(&self) -> bool {
        matches!(self.message_type, MessageType::Reply)
    }

    /// The thread this message announces or starts, if any.
    ///
    /// - A thread-created notice (type 18) sits in the parent channel and
    ///   names the thread in `message_reference.channel_id`. Its own id is
    ///   usually the thread's, but not always.
    /// - A thread starter message (type 21) is the first message of the
    ///   thread, its `channel_id`; its `message_reference` is the message in
    ///   the parent that the thread was started from.
    /// - Any other message that a thread was started from carries the
    ///   `thread`, whose id is the message's own.
    pub fn thread_id(&self) -> Option<&str> {
        let started = || self.thread.as_ref()?.get("id")?.as_str();
        match self.message_type {
            MessageType::ThreadCreated => self
                .message_reference
                .as_ref()
                .and_then(|reference| reference.channel_id.as_deref())
                .or_else(started),
            MessageType::ThreadStarterMessage => Some(&self.channel_id),
            _ => started(),
        }
    }

    /// Whether the message has been crossposted to follower channels.
    pub fn is_crosspost(&self) -> bool {
        self.flags.contains(MessageFlags::IS_CROSSPOST)
    }

    /// Whether this message forwards another one (reference type 1); the
    /// source is in `message_reference` and its copy in `message_snapshots`.
    pub fn is_forward(&self) -> bool {
        self.message_reference
            .as_ref()
            .is_some_and(|reference| reference.reference_type == Some(1))
    }
}

/// A textual channel mentioned in a message (only present for crossposted
/// messages; see Discord docs for `mention_channels`).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChannelMention {
    pub id: String,
    pub guild_id: String,
    /// Discord channel type integer.
    #[serde(rename = "type")]
    pub type_: u8,
    pub name: String,
}

/// Rich Presence-style activity attached to a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageActivity {
    /// Type of message activity (1=JOIN, 2=SPECTATE, 3=LISTEN, 5=JOIN_REQUEST).
    #[serde(rename = "type")]
    pub activity_type: u8,
    /// `party_id` from a Rich Presence event.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub party_id: Option<String>,
}

/// Minimal sticker reference attached to a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StickerItem {
    pub id: String,
    pub name: String,
    /// Sticker format type (1=PNG, 2=APNG, 3=LOTTIE, 4=GIF).
    pub format_type: u8,
}

/// Data attached to a `ROLE_SUBSCRIPTION_PURCHASE` system message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoleSubscriptionData {
    pub role_subscription_listing_id: String,
    pub tier_name: String,
    pub total_months_subscribed: u32,
    pub is_renewal: bool,
}

/// Information about a call started in a DM or Group DM message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageCall {
    /// User IDs of those who participated in the call.
    #[serde(default)]
    pub participants: Vec<String>,
    /// ISO 8601 timestamp when the call ended, if it has ended.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub ended_timestamp: Option<String>,
}

/// A Discord poll attached to a message.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Poll {
    /// The question text.
    pub question: PollMedia,
    /// The available answers.
    pub answers: Vec<PollAnswer>,
    /// ISO 8601 expiry time.
    pub expiry: Option<String>,
    /// Whether this is a multi-select poll.
    #[serde(default)]
    pub allow_multiselect: bool,
    /// Layout type: 1 = DEFAULT.
    #[serde(default = "default_layout")]
    pub layout_type: u8,
    /// Results (present when poll has ended or `with_results=true`).
    #[serde(default)]
    pub results: Option<PollResults>,
}

fn default_layout() -> u8 {
    1
}

/// Text/emoji content used for poll questions and answers.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct PollMedia {
    /// Display text.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    /// Emoji — either `{"id": "snowflake"}` for custom or `{"name": "🎉"}` for
    /// Unicode.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emoji: Option<serde_json::Value>,
}

/// A single answer option in a poll.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollAnswer {
    /// Answer index (1-based, assigned by Discord).
    pub answer_id: u64,
    /// Display content.
    pub poll_media: PollMedia,
}

/// Vote counts after a poll closes.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollResults {
    /// Whether the results are finalized.
    #[serde(default)]
    pub is_finalized: bool,
    /// Per-answer vote counts.
    pub answer_counts: Vec<PollAnswerCount>,
}

/// Vote count for a single poll answer.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct PollAnswerCount {
    pub id: u64,
    pub count: u64,
    /// Whether the current user voted for this answer.
    #[serde(default)]
    pub me_voted: bool,
}

/// Message attachment
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Attachment {
    pub id: String,
    pub filename: String,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    pub size: u64,
    pub url: String,
    pub proxy_url: String,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub width: Option<u32>,
    #[serde(default)]
    pub ephemeral: bool,
    /// Display title for the attachment.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub title: Option<String>,
    /// Duration of the audio file in seconds (voice messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_secs: Option<f64>,
    /// Base64-encoded sampled waveform preview (voice messages only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub waveform: Option<String>,
    /// Attachment flags bitfield.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
}

impl Attachment {
    /// Decode the raw `flags` bitfield into typed [`AttachmentFlags`], if
    /// present. Bits this crate does not name are kept.
    pub fn flag_bits(&self) -> Option<crate::types::enums::AttachmentFlags> {
        self.flags
            .map(crate::types::enums::AttachmentFlags::from_bits_retain)
    }
}

/// Message embed
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Embed {
    #[serde(default)]
    pub title: Option<String>,
    #[serde(default, rename = "type")]
    pub embed_type: Option<String>,
    #[serde(default)]
    pub description: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub timestamp: Option<String>,
    #[serde(default)]
    pub color: Option<u32>,
    #[serde(default)]
    pub footer: Option<EmbedFooter>,
    #[serde(default)]
    pub image: Option<EmbedMedia>,
    #[serde(default)]
    pub thumbnail: Option<EmbedMedia>,
    #[serde(default)]
    pub video: Option<EmbedMedia>,
    #[serde(default)]
    pub provider: Option<EmbedProvider>,
    #[serde(default)]
    pub author: Option<EmbedAuthor>,
    #[serde(default)]
    pub fields: Vec<EmbedField>,
    /// Embed flags bitfield (1<<5 = IS_CONTENT_INVENTORY_ENTRY).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EmbedFooter {
    pub text: String,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub proxy_icon_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EmbedMedia {
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub proxy_url: Option<String>,
    #[serde(default)]
    pub height: Option<u32>,
    #[serde(default)]
    pub width: Option<u32>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EmbedProvider {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EmbedAuthor {
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub proxy_icon_url: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct EmbedField {
    pub name: String,
    pub value: String,
    #[serde(default)]
    pub inline: bool,
}

/// Message reaction
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Reaction {
    pub count: u32,
    #[serde(default)]
    pub me: bool,
    pub emoji: Emoji,
    /// Breakdown of normal vs super (burst) reaction counts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub count_details: Option<ReactionCountDetails>,
    /// Whether the current user super-reacted using this emoji.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub me_burst: Option<bool>,
    /// Hex color codes used for super-reaction burst animation (e.g. "#FF0000").
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub burst_colors: Option<Vec<String>>,
}

/// Breakdown of reaction counts split between normal and super (burst) reactions.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ReactionCountDetails {
    /// Number of super (burst) reactions.
    pub burst: u64,
    /// Number of normal reactions.
    pub normal: u64,
}

/// Discord emoji
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Emoji {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub animated: bool,
}

/// Message reference for replies
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageReference {
    /// Reference type: 0 = DEFAULT (reply), 1 = FORWARD.
    #[serde(default, rename = "type", skip_serializing_if = "Option::is_none")]
    pub reference_type: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
}

/// Request payload for sending a message
#[derive(Debug, Clone, Serialize, Default)]
pub struct SendMessageRequest<'a> {
    pub content: &'a str,
    pub tts: bool,
    pub flags: u64,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message_reference: Option<MessageReference>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nonce: Option<&'a str>,
    /// Mobile-client telemetry field. **Must be `None` for real bot tokens**
    /// — Discord's bot endpoint rejects POST /channels/{id}/messages with
    /// HTTP 403 `code 40333 "internal network error"` when this field is
    /// present (it's a user-account-only fingerprint and bot endpoints
    /// validate strictly). For self-bot user tokens you may pass
    /// `Some("unknown")`, `Some("wifi")` etc. to mimic the Discord mobile
    /// client; the `send_message` helper does not set it, so use the
    /// builder if you specifically need it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mobile_network_type: Option<&'a str>,
}

/// Request payload for editing a message
#[derive(Debug, Clone, Serialize, Default)]
pub struct EditMessageRequest<'a> {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
}

/// A single pinned message entry from `GET /channels/{id}/messages/pins`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessagePin {
    /// ISO 8601 timestamp recording when this message was pinned.
    pub pinned_at: String,
    /// The pinned message itself.
    pub message: Message,
}

/// Paginated response wrapper for `GET /channels/{id}/messages/pins`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessagePinsResponse {
    /// Pin entries for the current page, newest pin first.
    pub items: Vec<MessagePin>,
    /// Whether additional pages of pinned messages remain.
    pub has_more: bool,
}

/// Forwarded-message snapshot (immutable copy of the source message).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageSnapshot {
    /// The snapshotted (frozen) message contents.
    pub message: MessageSnapshotInner,
}

/// Inner payload of a [`MessageSnapshot`] — a subset of the [`Message`] fields
/// that Discord captures at forward time.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageSnapshotInner {
    /// Numeric Discord message type at the moment of the snapshot.
    #[serde(rename = "type")]
    pub message_type: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub embeds: Option<Vec<Embed>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<Attachment>>,
    pub timestamp: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub edited_timestamp: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mentions: Option<Vec<crate::types::user::User>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub mention_roles: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub stickers: Option<Vec<serde_json::Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sticker_items: Option<Vec<StickerItem>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub components: Option<Vec<serde_json::Value>>,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::AttachmentFlags;

    fn message(extra: serde_json::Value) -> Message {
        let mut value = json!({
            "id": "2", "channel_id": "9", "content": "", "type": 0,
            "timestamp": "2026-01-01T00:00:00+00:00",
            "author": { "id": "7", "username": "a" }
        });
        value
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        serde_json::from_value(value).expect("message parses")
    }

    #[test]
    fn a_forward_keeps_its_source_reference() {
        let forward = message(json!({
            "message_reference": { "type": 1, "message_id": "5", "channel_id": "6" }
        }));
        let reference = forward.message_reference.as_ref().expect("reference kept");
        assert_eq!(reference.message_id.as_deref(), Some("5"));
        assert_eq!(reference.channel_id.as_deref(), Some("6"));
        assert!(forward.is_forward());
        assert!(!message(json!({})).is_forward());
    }

    #[test]
    fn a_reply_to_a_deleted_message_keeps_the_target_id() {
        let reply = message(json!({
            "type": 19,
            "referenced_message": null,
            "message_reference": { "message_id": "5", "channel_id": "9" }
        }));
        assert!(reply.referenced_message.is_none());
        assert_eq!(
            reply
                .message_reference
                .and_then(|r| r.message_id)
                .as_deref(),
            Some("5")
        );
    }

    #[test]
    fn a_thread_starter_message_is_not_a_reply() {
        let starter = message(json!({
            "type": 21,
            "referenced_message": {
                "id": "5", "channel_id": "6", "content": "topic", "type": 0,
                "timestamp": "2026-01-01T00:00:00+00:00",
                "author": { "id": "7", "username": "a" }
            },
            "message_reference": { "message_id": "5", "channel_id": "6" }
        }));
        assert!(starter.referenced_message.is_some());
        assert!(
            !starter.is_reply(),
            "type 21 starts a thread, it replies to nothing"
        );
        assert!(message(json!({ "type": 19, "referenced_message": null })).is_reply());
    }

    #[test]
    fn thread_id_follows_the_message_type() {
        let notice = message(json!({
            "type": 18, "channel_type": 0,
            "message_reference": { "type": 0, "channel_id": "30", "guild_id": "1" }
        }));
        assert_eq!(
            notice.thread_id(),
            Some("30"),
            "a type 18 notice names the thread in its reference, not its own id"
        );
        let starter = message(json!({
            "type": 21, "channel_id": "40", "channel_type": 11,
            "message_reference": { "type": 0, "message_id": "40", "channel_id": "9" }
        }));
        assert_eq!(starter.thread_id(), Some("40"));
        assert_eq!(starter.channel_type, Some(ChannelType::PublicThread));
        let source =
            message(json!({ "id": "50", "flags": 32, "thread": { "id": "50", "type": 11 } }));
        assert_eq!(source.thread_id(), Some("50"));
        let plain = message(json!({}));
        assert_eq!(plain.thread_id(), None);
        assert_eq!(
            plain.channel_type, None,
            "REST messages carry no channel_type"
        );
    }

    #[test]
    fn unknown_flag_bits_survive() {
        let flags: u64 = (1 << 3) | (1 << 40);
        let msg = message(json!({ "flags": flags }));
        assert_eq!(msg.flags.bits(), flags);
        assert_eq!(serde_json::to_value(msg.flags).unwrap(), json!(flags));
        let attachment: Attachment = serde_json::from_value(json!({
            "id": "1", "filename": "a.png", "size": 1, "url": "u", "proxy_url": "p",
            "flags": (1 << 3) | (1 << 6)
        }))
        .unwrap();
        assert!(attachment
            .flag_bits()
            .is_some_and(|bits| bits.contains(AttachmentFlags::IS_SPOILER)));
    }

    #[test]
    fn a_zero_id_reads_as_none_instead_of_panicking() {
        let msg = message(json!({ "id": "0", "channel_id": "0", "guild_id": "0" }));
        assert_eq!(msg.message_id(), None);
        assert_eq!(msg.channel_id_typed(), None);
        assert_eq!(msg.guild_id_typed(), None);
        assert_eq!(msg.author_id(), Some(UserId::new(7)));
    }
}
