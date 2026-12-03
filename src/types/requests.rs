//! Common request structures for Discord API
//!
//! Edit (PATCH) requests leave out every field that is `None`, so Discord
//! keeps its value. A field Discord clears with JSON `null` is an
//! `Option<Option<T>>`: `None` leaves it unchanged, `Some(None)` sends `null`
//! and clears it, and `Some(Some(value))` sets it.

use std::collections::HashMap;

use serde::Serialize;

use crate::types::message::{PollAnswer, PollMedia};

/// An empty request body for PUT/POST requests that don't need a payload.
/// This is a zero-sized type (ZST) to avoid allocations.
#[derive(Debug, Clone, Copy, Default, Serialize)]
pub struct EmptyRequest;

/// Static instance of EmptyRequest for reuse
pub static EMPTY_REQUEST: EmptyRequest = EmptyRequest;

/// Request body for POST /guilds/{id}/roles (create a role)
#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateRoleRequest {
    /// Role name (default: "new role")
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Permission bitfield as a string
    #[serde(skip_serializing_if = "Option::is_none")]
    pub permissions: Option<String>,
    /// RGB color value (0 = default)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub color: Option<u32>,
    /// Whether to display members with this role separately in the sidebar
    #[serde(skip_serializing_if = "Option::is_none")]
    pub hoist: Option<bool>,
    /// Whether this role should be mentionable
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mentionable: Option<bool>,
}

/// Request body for PATCH /guilds/{id}/roles/{role_id} (edit a role)
///
/// Identical shape to [`CreateRoleRequest`] — all fields optional.
pub type EditRoleRequest = CreateRoleRequest;

/// A file attachment to send with a message.
///
/// Discord's multipart upload uses `files[N]` form fields alongside a
/// `payload_json` field that carries the rest of the message body.
#[derive(Debug, Clone)]
pub struct CreateAttachment {
    /// File name shown in Discord (e.g. `"screenshot.png"`)
    pub filename: String,
    /// Raw file bytes
    pub data: Vec<u8>,
    /// MIME type (e.g. `"image/png"`). Defaults to
    /// `"application/octet-stream"`.
    pub mime_type: String,
    /// Optional description shown as alt-text on images
    pub description: Option<String>,
}

impl CreateAttachment {
    /// Create an attachment from raw bytes, inferring no MIME type.
    pub fn bytes(filename: impl Into<String>, data: Vec<u8>) -> Self {
        Self {
            filename: filename.into(),
            data,
            mime_type: "application/octet-stream".to_string(),
            description: None,
        }
    }

    /// Create an attachment and set an explicit MIME type.
    pub fn with_mime(
        filename: impl Into<String>,
        data: Vec<u8>,
        mime_type: impl Into<String>,
    ) -> Self {
        Self {
            filename: filename.into(),
            data,
            mime_type: mime_type.into(),
            description: None,
        }
    }

    /// Set alt-text description for this attachment (shown for images).
    pub fn description(mut self, desc: impl Into<String>) -> Self {
        self.description = Some(desc.into());
        self
    }
}

/// Request body for POST /channels/{id}/threads or POST
/// /channels/{id}/messages/{msg}/threads
#[derive(Debug, Clone, Serialize)]
pub struct CreateThreadRequest {
    /// Thread name (1–100 characters)
    pub name: String,
    /// Auto-archive duration in minutes (60, 1440, 4320, 10080)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_archive_duration: Option<u32>,
    /// Slowmode rate-limit in seconds (0–21600)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_user: Option<u32>,
    /// Channel type — only used when creating a thread not from a message.
    /// 11 = PUBLIC_THREAD, 12 = PRIVATE_THREAD
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub channel_type: Option<u8>,
    /// Whether the thread is invitable (private threads only)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invitable: Option<bool>,
    /// Forum/media channel: tag IDs (snowflakes) to apply to the thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_tags: Option<Vec<String>>,
    /// Forum/media channel: first-message payload sent with the thread.
    /// Required when creating a thread in a forum or media channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub message: Option<serde_json::Value>,
}

impl CreateThreadRequest {
    /// Create a public thread.
    pub fn public(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            auto_archive_duration: None,
            rate_limit_per_user: None,
            channel_type: Some(11),
            invitable: None,
            applied_tags: None,
            message: None,
        }
    }

    /// Create a private thread.
    pub fn private(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            auto_archive_duration: None,
            rate_limit_per_user: None,
            channel_type: Some(12),
            invitable: None,
            applied_tags: None,
            message: None,
        }
    }

    /// Set auto-archive duration (minutes).
    pub fn auto_archive(mut self, minutes: u32) -> Self {
        self.auto_archive_duration = Some(minutes);
        self
    }

    /// Set forum/media-channel tag IDs to apply to the new thread.
    pub fn applied_tags(mut self, tag_ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.applied_tags = Some(tag_ids.into_iter().map(Into::into).collect());
        self
    }

    /// Set the first-message payload for a forum/media-channel thread.
    pub fn message(mut self, message: serde_json::Value) -> Self {
        self.message = Some(message);
        self
    }
}

/// First-message payload used when creating a thread in a forum or media
/// channel via [`CreateThreadRequest::message`].
///
/// Mirrors a partial Discord message create payload — every field is optional
/// but at least one of `content`, `embeds`, `sticker_ids`, `components`, or
/// `attachments` must be set for Discord to accept the request.
#[derive(Debug, Clone, Default, Serialize)]
pub struct ForumThreadMessage {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub embeds: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allowed_mentions: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub components: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub sticker_ids: Option<Vec<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub attachments: Option<Vec<serde_json::Value>>,
}

/// Request body for PATCH /channels/{id} when editing a thread
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditThreadRequest {
    /// New thread name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Whether the thread is archived
    #[serde(skip_serializing_if = "Option::is_none")]
    pub archived: Option<bool>,
    /// Auto-archive duration in minutes
    #[serde(skip_serializing_if = "Option::is_none")]
    pub auto_archive_duration: Option<u32>,
    /// Whether the thread is locked (only moderators can unarchive)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub locked: Option<bool>,
    /// Slowmode rate-limit in seconds
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_user: Option<u32>,
    /// Whether non-moderators can add other non-moderators (private threads only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub invitable: Option<bool>,
    /// Channel/thread flags bitfield (e.g. PINNED = 1 << 1 for forum/media threads).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
    /// Forum/media-channel tag IDs applied to this thread.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub applied_tags: Option<Vec<String>>,
}

/// Request body for POST /channels/{id}/webhooks (create a webhook).
#[derive(Debug, Clone, Serialize)]
pub struct CreateWebhookRequest {
    /// Webhook name (1–80 characters)
    pub name: String,
    /// Base64 avatar data URI (optional)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<String>,
}

/// Request body for PATCH /webhooks/{id}[/{token}] (edit a webhook).
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditWebhookRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Base64 avatar data URI. `Some(None)` resets to the default avatar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<Option<String>>,
    /// Move webhook to a different channel (requires MANAGE_WEBHOOKS)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
}

/// Request body for POST /webhooks/{id}/{token} (execute a webhook).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ExecuteWebhookRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    /// Override the webhook's default username for this message
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// Override the webhook's default avatar URL for this message
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar_url: Option<String>,
    #[serde(default)]
    pub tts: bool,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub embeds: Vec<serde_json::Value>,
}

/// Request body for POST /guilds/{id}/emojis (create a guild emoji).
#[derive(Debug, Clone, Serialize)]
pub struct CreateEmojiRequest {
    /// Emoji name
    pub name: String,
    /// Base64-encoded image data URI: `"data:image/png;base64,..."`.
    /// PNG, JPG, or GIF (animated). Max 256 KB.
    pub image: String,
    /// Role IDs that can use this emoji (empty = all roles)
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub roles: Vec<String>,
}

/// Request body for PATCH /guilds/{id}/emojis/{emoji_id} (edit a guild emoji).
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditEmojiRequest {
    /// New emoji name
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New role restriction list (empty vec = unrestrict)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<String>>,
}

/// Request body for PATCH /guilds/{id}/stickers/{sticker_id} (edit a guild
/// sticker).
///
/// Sticker creation uses multipart form data — use
/// `DiscordHttpClient::post_multipart` with the sticker file as a `files[0]`
/// part and these fields as `payload_json`.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditStickerRequest {
    /// New sticker name (2–30 characters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description (2–100 characters, or empty string to clear).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// New autocomplete / search tags (max 200 characters, comma-separated).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub tags: Option<String>,
}

/// Request body for POST /guilds (create a new guild).
///
/// Only `name` is required; all other fields are optional.
#[derive(Debug, Clone, Serialize)]
pub struct CreateGuildRequest {
    /// Guild name (2–100 characters)
    pub name: String,
    /// Guild icon as a base64 data URI (`"data:image/png;base64,..."`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<String>,
    /// Verification level (0=NONE … 4=VERY_HIGH)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_level: Option<u8>,
    /// Default message notification level (0=ALL_MESSAGES, 1=ONLY_MENTIONS)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_message_notifications: Option<u8>,
    /// Explicit content filter level (0=DISABLED, 1=MEMBERS_WITHOUT_ROLES,
    /// 2=ALL_MEMBERS)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_content_filter: Option<u8>,
}

impl CreateGuildRequest {
    /// Create a minimal request with just a name.
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            icon: None,
            verification_level: None,
            default_message_notifications: None,
            explicit_content_filter: None,
        }
    }
}

/// Request body for PATCH /guilds/{id} (edit guild settings).
///
/// All fields are optional — only the fields you set will be sent.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditGuildRequest {
    /// New guild name (2–100 characters)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description (max 120 chars, community guilds only). `Some(None)`
    /// removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<Option<String>>,
    /// Guild icon as a base64 data URI (`"data:image/png;base64,..."`).
    /// `Some(None)` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub icon: Option<Option<String>>,
    /// Guild banner as a base64 data URI (requires BANNER feature).
    /// `Some(None)` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banner: Option<Option<String>>,
    /// Guild splash as a base64 data URI (requires INVITE_SPLASH feature).
    /// `Some(None)` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub splash: Option<Option<String>>,
    /// AFK channel snowflake ID. `Some(None)` removes the AFK channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub afk_channel_id: Option<Option<String>>,
    /// AFK timeout in seconds (60, 300, 900, 1800, 3600)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub afk_timeout: Option<u32>,
    /// Verification level (0=NONE … 4=VERY_HIGH)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub verification_level: Option<u8>,
    /// Default message notification level (0=ALL_MESSAGES, 1=ONLY_MENTIONS)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_message_notifications: Option<u8>,
    /// Explicit content filter level (0=DISABLED, 1=MEMBERS_WITHOUT_ROLES,
    /// 2=ALL_MEMBERS)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub explicit_content_filter: Option<u8>,
    /// System channel snowflake ID (for join messages etc.). `Some(None)`
    /// removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub system_channel_id: Option<Option<String>>,
    /// Rules channel snowflake ID (community guilds). `Some(None)` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rules_channel_id: Option<Option<String>>,
    /// Public updates channel snowflake ID (community guilds). `Some(None)`
    /// removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub public_updates_channel_id: Option<Option<String>>,
    /// Preferred locale (e.g. `"en-US"`)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub preferred_locale: Option<String>,
}

/// Request body for the `poll` field inside a `CreateMessage` payload.
///
/// To send a poll, include this in the message body's `poll` field.
#[derive(Debug, Clone, Serialize)]
pub struct CreatePollRequest {
    /// The question text (max 300 characters).
    pub question: PollMedia,
    /// Answer options (1-10 entries).
    pub answers: Vec<PollAnswer>,
    /// How long the poll should run, in hours (max 32 days = 768 hours).
    pub duration: u32,
    /// Whether voters may select more than one answer.
    #[serde(default)]
    pub allow_multiselect: bool,
    /// Layout type: 1 = DEFAULT (only valid value currently).
    #[serde(default = "default_layout_type")]
    pub layout_type: u8,
}

#[allow(dead_code)]
fn default_layout_type() -> u8 {
    1
}

/// Request body for POST or PATCH /guilds/{id}/auto-moderation/rules.
///
/// For creates, `name`, `event_type`, `trigger_type`, and `actions` are
/// required. For edits, all fields are optional — only set fields are sent.
#[derive(Debug, Clone, Default, Serialize)]
pub struct AutoModerationRuleRequest {
    /// Rule name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Event type: 1=MESSAGE_SEND, 2=MEMBER_UPDATE.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub event_type: Option<u8>,
    /// Trigger type (immutable after creation): 1=KEYWORD, 3=SPAM,
    /// 4=KEYWORD_PRESET, 5=MENTION_SPAM, 6=MEMBER_PROFILE, as in
    /// [`AutoModerationTriggerType`](crate::types::AutoModerationTriggerType).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_type: Option<u8>,
    /// Trigger metadata — shape depends on `trigger_type`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub trigger_metadata: Option<serde_json::Value>,
    /// Actions to take when the rule fires.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub actions: Option<Vec<serde_json::Value>>,
    /// Whether the rule is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Channel IDs exempt from this rule (max 50).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exempt_channels: Option<Vec<String>>,
    /// Role IDs exempt from this rule (max 20).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub exempt_roles: Option<Vec<String>>,
}

/// Request body for POST /guilds/{id}/scheduled-events (create a scheduled
/// event).
#[derive(Debug, Clone, Serialize)]
pub struct CreateScheduledEventRequest {
    /// Stage/voice channel ID (required for STAGE_INSTANCE and VOICE types).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// Additional metadata (required for EXTERNAL type: `location` field).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_metadata: Option<serde_json::Value>,
    /// Event name (1-100 characters).
    pub name: String,
    /// Privacy level (2 = GUILD_ONLY).
    pub privacy_level: u8,
    /// ISO 8601 scheduled start time.
    pub scheduled_start_time: String,
    /// ISO 8601 scheduled end time (required for EXTERNAL type).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_end_time: Option<String>,
    /// Description (1-1000 characters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Entity type: 1=STAGE_INSTANCE, 2=VOICE, 3=EXTERNAL.
    pub entity_type: u8,
    /// Cover image as a base64 data URI.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// Request body for PATCH /guilds/{id}/scheduled-events/{event_id}.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditScheduledEventRequest {
    /// Stage or voice channel. Must be `Some(None)` when changing
    /// `entity_type` to EXTERNAL.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<Option<String>>,
    /// `Some(Value::Null)` removes the metadata.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_metadata: Option<serde_json::Value>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy_level: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_start_time: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub scheduled_end_time: Option<String>,
    /// `Some(None)` removes the description.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<Option<String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub entity_type: Option<u8>,
    /// New status: 2=ACTIVE (start), 3=COMPLETED (end), 4=CANCELLED.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub status: Option<u8>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub image: Option<String>,
}

/// Request body for POST /stage-instances
#[derive(Debug, Clone, Serialize)]
pub struct CreateStageInstanceRequest {
    /// The channel ID of the stage channel.
    pub channel_id: String,
    /// The topic of the stage instance (1-120 characters).
    pub topic: String,
    /// The privacy level: 1 = PUBLIC, 2 = GUILD_ONLY (default).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy_level: Option<u8>,
    /// Whether to notify @everyone that a stage has started. Requires
    /// `MENTION_EVERYONE`.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub send_start_notification: Option<bool>,
    /// Optional guild scheduled event ID to associate with the stage instance.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub guild_scheduled_event_id: Option<String>,
}

/// Request body for PATCH /stage-instances/{channel_id}
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditStageInstanceRequest {
    /// New topic (1-120 characters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// New privacy level.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub privacy_level: Option<u8>,
}

/// Request body for PATCH /guilds/{id}/voice-states/@me or
/// /voice-states/{user_id}
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditVoiceStateRequest {
    /// The channel the user is currently in.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    /// ISO 8601 time of the current user's request to speak (own voice
    /// state only). `Some(None)` withdraws the request.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub request_to_speak_timestamp: Option<Option<String>>,
    /// Whether to suppress the user (bot/moderator action).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub suppress: Option<bool>,
}

/// Request body for PATCH /users/@me (edit own profile)
///
/// All fields are optional — only included fields are sent to Discord.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditProfileRequest {
    /// New username (rate-limited to 2 changes per hour)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub username: Option<String>,
    /// New avatar as a base64-encoded data URI, e.g.
    /// `"data:image/png;base64,..."`. `Some(None)` removes the avatar.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub avatar: Option<Option<String>>,
    /// New banner as a base64-encoded data URI. `Some(None)` removes the
    /// banner.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub banner: Option<Option<String>>,
    /// Bio shown on the profile card (user-accounts only, max 190 chars)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bio: Option<String>,
    /// Pronouns shown on the profile card (user-accounts only, max 40 chars)
    #[serde(skip_serializing_if = "Option::is_none")]
    pub pronouns: Option<String>,
    /// Accent colour as a decimal integer (used when no banner is set).
    /// `Some(None)` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub accent_color: Option<Option<u32>>,
}

/// Request body for POST /guilds/{id}/soundboard-sounds (create a soundboard
/// sound).
///
/// The audio file must be sent as a `sound_file` multipart field — use
/// `DiscordHttpClient::post_raw_multipart` with these fields baked into the
/// form.
#[derive(Debug, Clone, Serialize)]
pub struct CreateSoundboardSoundRequest {
    /// Sound name (2-32 characters).
    pub name: String,
    /// Base64-encoded audio data URI (mp3 or ogg, max 512 KB).
    pub sound: String,
    /// Playback volume (0.0–1.0, default 1.0).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    /// Custom emoji ID to associate with the sound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emoji_id: Option<String>,
    /// Unicode emoji to associate with the sound.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emoji_name: Option<String>,
}

/// Request body for PATCH /guilds/{id}/soundboard-sounds/{sound_id}.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditSoundboardSoundRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub volume: Option<f64>,
    /// Custom emoji ID. `Some(None)` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emoji_id: Option<Option<String>>,
    /// Unicode emoji. `Some(None)` removes it.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub emoji_name: Option<Option<String>>,
}

/// Request body for POST /channels/{id}/send-soundboard-sound.
#[derive(Debug, Clone, Serialize)]
pub struct SendSoundboardSoundRequest {
    /// The ID of the sound to play.
    pub sound_id: String,
    /// The guild ID the sound belongs to (`None` for default sounds).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub source_guild_id: Option<String>,
}

/// Request body for POST application command endpoints, and one command of a
/// bulk overwrite (PUT). Edits use [`EditCommandRequest`].
#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateCommandRequest {
    /// Command name (1-32 chars; lowercase alphanumeric + hyphens for
    /// CHAT_INPUT).
    pub name: String,
    /// Description (1-100 chars for CHAT_INPUT; empty string for USER/MESSAGE).
    #[serde(default)]
    pub description: String,
    /// Command type: 1=CHAT_INPUT (default), 2=USER, 3=MESSAGE.
    #[serde(skip_serializing_if = "Option::is_none", rename = "type")]
    pub command_type: Option<u8>,
    /// Parameters / subcommands.
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub options: Vec<serde_json::Value>,
    /// Whether to enable in DMs (global commands only, default true).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dm_permission: Option<bool>,
    /// Default member permissions (permission bitfield string).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_member_permissions: Option<String>,
    /// Whether the command is age-restricted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nsfw: Option<bool>,
}

/// Request body for PATCH application command endpoints (edit a command).
///
/// Only the fields that are set are sent; Discord keeps the rest.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditCommandRequest {
    /// New command name (1-32 chars).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New description (1-100 chars for CHAT_INPUT).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
    /// Replaces every parameter / subcommand; `Some(vec![])` removes them all.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<serde_json::Value>>,
    /// Whether to enable in DMs (global commands only).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub dm_permission: Option<bool>,
    /// Default member permissions (permission bitfield string). `Some(None)`
    /// resets to the default, usable by everyone.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_member_permissions: Option<Option<String>>,
    /// Whether the command is age-restricted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nsfw: Option<bool>,
}

/// Request body for POST /interactions/{id}/{token}/callback.
#[derive(Debug, Clone, Serialize)]
pub struct CreateInteractionResponseRequest {
    /// Interaction callback type.
    /// 1=PONG, 4=CHANNEL_MESSAGE_WITH_SOURCE, 5=DEFERRED_CHANNEL_MESSAGE,
    /// 6=DEFERRED_UPDATE_MESSAGE, 7=UPDATE_MESSAGE, 9=MODAL.
    #[serde(rename = "type")]
    pub response_type: u8,
    /// Response data (omit for PONG and DEFERRED types).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub data: Option<serde_json::Value>,
}

impl CreateInteractionResponseRequest {
    /// Send a visible message as the interaction response (type 4).
    ///
    /// Mirrors serenity's `CreateInteractionResponse::Message(...)`.
    pub fn message(content: impl Into<String>) -> Self {
        Self {
            response_type: 4,
            data: Some(serde_json::json!({ "content": content.into() })),
        }
    }

    /// Send an ephemeral (only-visible-to-invoker) message as the response
    /// (type 4 + flag 64).
    ///
    /// Mirrors serenity's `CreateInteractionResponseMessage::ephemeral(true)`.
    pub fn ephemeral(content: impl Into<String>) -> Self {
        Self {
            response_type: 4,
            data: Some(serde_json::json!({ "content": content.into(), "flags": 64u64 })),
        }
    }

    /// Show a "thinking…" loading indicator; follow up with
    /// [`create_followup_message`] (type 5).
    ///
    /// Mirrors serenity's `CreateInteractionResponse::Defer(...)`.
    pub fn defer() -> Self {
        Self {
            response_type: 5,
            data: None,
        }
    }

    /// Silently defer a component interaction (keeps the original message
    /// unchanged, type 6).
    ///
    /// Mirrors serenity's `CreateInteractionResponse::Acknowledge`.
    pub fn defer_update() -> Self {
        Self {
            response_type: 6,
            data: None,
        }
    }

    /// Edit the original component message in-place (type 7).
    pub fn update_message(content: impl Into<String>) -> Self {
        Self {
            response_type: 7,
            data: Some(serde_json::json!({ "content": content.into() })),
        }
    }

    /// Show a modal dialog (type 9).
    ///
    /// `modal_data` should be a JSON object with `custom_id`, `title`, and
    /// `components` matching Discord's `ModalSubmitInteraction` schema.
    ///
    /// Mirrors serenity's `CreateInteractionResponse::Modal(CreateModal)`.
    pub fn modal(modal_data: serde_json::Value) -> Self {
        Self {
            response_type: 9,
            data: Some(modal_data),
        }
    }
}

/// Request body for followup messages (POST /webhooks/{app_id}/{token}).
#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateFollowupMessageRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub content: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub embeds: Vec<serde_json::Value>,
    #[serde(skip_serializing_if = "Vec::is_empty", default)]
    pub components: Vec<serde_json::Value>,
    /// Set to 64 for an ephemeral message.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
}

/// Request body for POST /guilds/{id}/channels (create a guild channel).
#[derive(Debug, Clone, Serialize)]
pub struct CreateChannelRequest {
    /// Channel name (1–100 characters).
    pub name: String,
    /// Channel type (0 = text, 2 = voice, 4 = category, 5 = announcement, etc.)
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub channel_type: Option<u8>,
    /// Channel topic (text channels only, max 1024 characters).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// Slowmode rate limit in seconds (0–21600).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_user: Option<u32>,
    /// Bitrate in bps for voice channels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// Max voice channel user limit (0 = unlimited, 1–99).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_limit: Option<u32>,
    /// Whether the channel is NSFW.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nsfw: Option<bool>,
    /// ID of the parent category channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<String>,
    /// Sorting position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
}

impl CreateChannelRequest {
    pub fn new(name: impl Into<String>) -> Self {
        Self {
            name: name.into(),
            channel_type: None,
            topic: None,
            rate_limit_per_user: None,
            bitrate: None,
            user_limit: None,
            nsfw: None,
            parent_id: None,
            position: None,
        }
    }
}

/// Allowed-mentions control for a message payload.
///
/// Mirrors serenity's `CreateAllowedMentions`.  Controls which @mentions in
/// the message content will actually trigger notifications.
///
/// # Example
/// ```
/// use discord_user::AllowedMentions;
///
/// let mentions = AllowedMentions::new()
///     .everyone(false)
///     .replied_user(true);
/// ```
#[derive(Debug, Clone, Default, Serialize)]
pub struct AllowedMentions {
    /// Which categories of entities to parse from the content.
    /// Valid values in the array: `"roles"`, `"users"`, `"everyone"`.
    /// Leave empty and use `users` / `roles` lists for explicit opt-in.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub parse: Vec<String>,
    /// Explicit list of user IDs to mention.  Used when `parse` does not
    /// include `"users"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub users: Vec<String>,
    /// Explicit list of role IDs to mention.  Used when `parse` does not
    /// include `"roles"`.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub roles: Vec<String>,
    /// Whether the reply target should be pinged when this message is a reply.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub replied_user: Option<bool>,
}

impl AllowedMentions {
    /// Create a permissive default that pings users, roles, and @everyone
    /// (same as not sending `allowed_mentions` at all).
    pub fn new() -> Self {
        Self {
            parse: vec!["roles".into(), "users".into(), "everyone".into()],
            ..Default::default()
        }
    }

    /// Create a restrictive default — no pings for anyone.
    pub fn none() -> Self {
        Self::default()
    }

    /// Allow (or suppress) @everyone / @here pings.
    pub fn everyone(mut self, allow: bool) -> Self {
        if allow {
            if !self.parse.contains(&"everyone".to_string()) {
                self.parse.push("everyone".into());
            }
        } else {
            self.parse.retain(|s| s != "everyone");
        }
        self
    }

    /// Allow (or suppress) pinging all roles via @role mentions.
    pub fn all_roles(mut self, allow: bool) -> Self {
        if allow {
            if !self.parse.contains(&"roles".to_string()) {
                self.parse.push("roles".into());
            }
        } else {
            self.parse.retain(|s| s != "roles");
        }
        self
    }

    /// Allow (or suppress) pinging all users via @user mentions.
    pub fn all_users(mut self, allow: bool) -> Self {
        if allow {
            if !self.parse.contains(&"users".to_string()) {
                self.parse.push("users".into());
            }
        } else {
            self.parse.retain(|s| s != "users");
        }
        self
    }

    /// Explicitly allow pinging specific users (overrides `all_users`).
    pub fn users(mut self, user_ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.parse.retain(|s| s != "users");
        self.users = user_ids.into_iter().map(Into::into).collect();
        self
    }

    /// Explicitly allow pinging specific roles (overrides `all_roles`).
    pub fn roles(mut self, role_ids: impl IntoIterator<Item = impl Into<String>>) -> Self {
        self.parse.retain(|s| s != "roles");
        self.roles = role_ids.into_iter().map(Into::into).collect();
        self
    }

    /// Whether to ping the author of the message being replied to.
    pub fn replied_user(mut self, ping: bool) -> Self {
        self.replied_user = Some(ping);
        self
    }
}

/// Request body for PATCH /guilds/{id}/members/{user_id} (edit a guild member).
///
/// All fields are optional — only present fields are sent in the PATCH body.
/// Mirrors serenity's `EditMember` builder.
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditGuildMemberRequest {
    /// Change the member's server nickname. `Some("")` clears the nickname.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nick: Option<String>,
    /// Replace the member's role list with these role IDs.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub roles: Option<Vec<String>>,
    /// Server-mute the member in voice channels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mute: Option<bool>,
    /// Server-deafen the member in voice channels.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deaf: Option<bool>,
    /// Move member to a different voice channel. `Some(None)` disconnects
    /// them from voice.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<Option<String>>,
    /// ISO8601 timestamp until which the member is communication-disabled
    /// (timed out). `Some(None)` lifts an active timeout.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub communication_disabled_until: Option<Option<String>>,
    /// Guild member flags bitfield (e.g. BYPASSES_VERIFICATION = 1 << 2).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
}

impl EditGuildMemberRequest {
    /// Change only the server nickname.
    pub fn nick(nick: impl Into<String>) -> Self {
        Self {
            nick: Some(nick.into()),
            ..Default::default()
        }
    }

    /// Move to a specific voice channel.
    pub fn move_to_channel(channel_id: impl Into<String>) -> Self {
        Self {
            channel_id: Some(Some(channel_id.into())),
            ..Default::default()
        }
    }

    /// Disconnect from voice by clearing the channel.
    pub fn disconnect_voice() -> Self {
        Self {
            channel_id: Some(None),
            ..Default::default()
        }
    }

    /// Lift an active timeout.
    pub fn clear_timeout() -> Self {
        Self {
            communication_disabled_until: Some(None),
            ..Default::default()
        }
    }
}

/// Request body for PATCH /channels/{id} (edit a channel).
#[derive(Debug, Clone, Default, Serialize)]
pub struct EditChannelRequest {
    /// New channel name.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// New channel type (only 0 ↔ 5 conversion is supported).
    #[serde(rename = "type", skip_serializing_if = "Option::is_none")]
    pub channel_type: Option<u8>,
    /// New topic.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub topic: Option<String>,
    /// New bitrate (voice channels).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bitrate: Option<u32>,
    /// New user limit (voice channels).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub user_limit: Option<u32>,
    /// New slowmode rate limit in seconds.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub rate_limit_per_user: Option<u32>,
    /// New position.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub position: Option<u32>,
    /// New NSFW flag.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub nsfw: Option<bool>,
    /// Move to a different parent category. `Some(None)` moves the channel
    /// out of its category.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub parent_id: Option<Option<String>>,
    /// Forum/media-channel ForumTag set (loose typing — values follow the
    /// Discord ForumTag schema).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub available_tags: Option<Vec<serde_json::Value>>,
    /// Forum/media-channel default reaction emoji (DefaultReaction object:
    /// `{ "emoji_id": ..., "emoji_name": ... }`).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_reaction_emoji: Option<serde_json::Value>,
    /// Forum sort order: 0 = LATEST_ACTIVITY, 1 = CREATION_DATE. `Some(None)`
    /// resets it to not set.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_sort_order: Option<Option<u8>>,
    /// Forum layout: 0 = NOT_SET, 1 = LIST_VIEW, 2 = GALLERY_VIEW.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_forum_layout: Option<u8>,
    /// Channel flags bitfield (e.g. REQUIRE_TAG = 1 << 4,
    /// HIDE_MEDIA_DOWNLOAD_OPTIONS = 1 << 15).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
    /// Default `rate_limit_per_user` applied to newly created threads in this
    /// forum/media channel.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_thread_rate_limit_per_user: Option<u32>,
    /// Default auto-archive duration for threads created in this channel
    /// (60, 1440, 4320, or 10080 minutes).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_auto_archive_duration: Option<u32>,
}

/// Request body for PUT /channels/{id}/permissions/{overwrite_id}
/// (edit channel permission overwrite).
#[derive(Debug, Clone, Serialize)]
pub struct EditChannelPermissionsRequest {
    /// Allowed permissions bitfield as a string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub allow: Option<String>,
    /// Denied permissions bitfield as a string.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub deny: Option<String>,
    /// Overwrite type: 0 = role, 1 = member.
    #[serde(rename = "type")]
    pub overwrite_type: u8,
}

/// Request body for POST /channels/{id}/invites (create a channel invite).
///
/// All fields are optional — Discord applies sensible defaults.
#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateInviteRequest {
    /// Duration of invite in seconds before expiry (0 = never). Default 86400.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_age: Option<u32>,
    /// Max number of uses (0 = unlimited). Default 0.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub max_uses: Option<u32>,
    /// Whether the invite grants temporary membership.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub temporary: Option<bool>,
    /// If true, do not try to reuse a similar invite (useful for one-time
    /// links).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub unique: Option<bool>,
    /// Target type for stream/embedded invites: 1 = STREAM, 2 = EMBEDDED_APPLICATION.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_type: Option<u8>,
    /// Target user ID (required for STREAM invites).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_user_id: Option<String>,
    /// Target application ID (required for EMBEDDED_APPLICATION invites).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub target_application_id: Option<String>,
}

/// Request body for PATCH /guilds/{id}/welcome-screen.
#[derive(Debug, Clone, Default, Serialize)]
pub struct WelcomeScreenModifyRequest {
    /// Whether the welcome screen is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// Channels shown in the welcome screen (max 5).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub welcome_channels: Option<Vec<serde_json::Value>>,
    /// Server description shown in the welcome screen.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub description: Option<String>,
}

/// Request body for PUT /guilds/{guild.id}/onboarding (modify guild onboarding).
#[derive(Debug, Clone, Serialize)]
pub struct ModifyGuildOnboardingRequest {
    /// Prompts shown during onboarding and in customize community.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub prompts: Option<Vec<serde_json::Value>>,
    /// Channel IDs that members get opted into automatically.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub default_channel_ids: Option<Vec<String>>,
    /// Whether onboarding is enabled.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub enabled: Option<bool>,
    /// 0 = ONBOARDING_DEFAULT, 1 = ONBOARDING_ADVANCED.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub mode: Option<u8>,
}

/// Request body for POST /guilds/{id}/bulk-ban (bulk-ban guild members).
#[derive(Debug, Clone, Serialize)]
pub struct BulkBanRequest {
    /// User IDs to ban (max 200 per request).
    pub user_ids: Vec<String>,
    /// Number of seconds of message history to delete for each banned user
    /// (0–604800, i.e. up to 7 days).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub delete_message_seconds: Option<u32>,
}

/// Request body for POST /applications/{app_id}/entitlements
/// (create a test entitlement for development).
#[derive(Debug, Clone, Serialize)]
pub struct CreateTestEntitlementRequest {
    /// SKU snowflake ID this entitlement grants.
    pub sku_id: String,
    /// The owner this entitlement is granted to (guild ID or user ID).
    pub owner_id: String,
    /// Owner type: 1 = GUILD_SUBSCRIPTION, 2 = USER_SUBSCRIPTION.
    pub owner_type: u8,
}

/// Request body for PUT /applications/{id}/role-connections/metadata.
///
/// Wraps the metadata record array Discord expects for the bulk-replace
/// endpoint. Inner items follow the `ApplicationRoleConnectionMetadata` shape;
/// loose typing is used here until a typed struct exists.
#[derive(Debug, Clone, Default, Serialize)]
#[serde(transparent)]
pub struct ApplicationRoleConnectionMetadataPutRequest {
    /// The full metadata record set to apply (replaces existing records).
    pub records: Vec<serde_json::Value>,
}

/// Request body for POST /lobbies (create a lobby).
#[derive(Debug, Clone, Default, Serialize)]
pub struct CreateLobbyRequest {
    /// Arbitrary key/value metadata stored on the lobby (max 25 entries,
    /// 1024 chars per value).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
    /// Initial members for the lobby (LobbyMember-shaped objects).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<serde_json::Value>>,
    /// Seconds of inactivity before the lobby is automatically deleted.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_seconds: Option<u32>,
}

/// Request body for PATCH /lobbies/{lobby_id} (modify a lobby).
#[derive(Debug, Clone, Default, Serialize)]
pub struct ModifyLobbyRequest {
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub members: Option<Vec<serde_json::Value>>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub idle_timeout_seconds: Option<u32>,
}

/// Request body for PUT /lobbies/{lobby_id}/members/{user_id}
/// (add or update a single lobby member).
#[derive(Debug, Clone, Default, Serialize)]
pub struct AddLobbyMemberRequest {
    /// Per-member metadata stored on the lobby member.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub metadata: Option<HashMap<String, String>>,
    /// Lobby member flags bitfield (1 = CanLinkLobby).
    #[serde(skip_serializing_if = "Option::is_none")]
    pub flags: Option<u64>,
}

/// Request body for POST /lobbies/{lobby_id}/members/bulk
/// (add, update or remove up to 25 lobby members).
#[derive(Debug, Clone, Default, Serialize)]
#[serde(transparent)]
pub struct BulkUpdateLobbyMembersRequest {
    /// 1 to 25 objects of the form `{id, metadata?, flags?, additional_name?,
    /// remove_member?}`. Each is upserted unless `remove_member` is `true`;
    /// members not listed are left alone.
    pub members: Vec<serde_json::Value>,
}

/// Request body for PATCH /lobbies/{lobby_id}/channel-linking
/// (link a guild channel to a lobby).
#[derive(Debug, Clone, Serialize)]
pub struct LinkChannelToLobbyRequest {
    /// Snowflake ID of the channel to link.
    pub channel_id: String,
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn clearable_fields_send_null_and_unset_fields_are_left_out() {
        let body = serde_json::to_value(EditProfileRequest {
            avatar: Some(None),
            banner: Some(Some("data:image/png;base64,AA".into())),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(
            body,
            json!({ "avatar": null, "banner": "data:image/png;base64,AA" })
        );
        let body = serde_json::to_value(EditChannelRequest {
            parent_id: Some(None),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(body, json!({ "parent_id": null }));
        assert_eq!(
            serde_json::to_value(EditGuildRequest::default()).unwrap(),
            json!({})
        );
    }

    #[test]
    fn member_helpers_send_null_to_disconnect_and_lift_a_timeout() {
        assert_eq!(
            serde_json::to_value(EditGuildMemberRequest::disconnect_voice()).unwrap(),
            json!({ "channel_id": null })
        );
        assert_eq!(
            serde_json::to_value(EditGuildMemberRequest::clear_timeout()).unwrap(),
            json!({ "communication_disabled_until": null })
        );
        assert_eq!(
            serde_json::to_value(EditGuildMemberRequest::move_to_channel("5")).unwrap(),
            json!({ "channel_id": "5" })
        );
    }

    #[test]
    fn a_partial_command_edit_sends_only_what_is_set() {
        let body = serde_json::to_value(EditCommandRequest {
            nsfw: Some(true),
            options: Some(Vec::new()),
            ..Default::default()
        })
        .unwrap();
        assert_eq!(body, json!({ "nsfw": true, "options": [] }));
    }
}
