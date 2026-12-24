//! Typed event definitions and handlers for Discord gateway events
//!
//! This module provides type-safe event handling by defining strongly-typed
//! event structs that are automatically deserialized from gateway dispatch
//! events.

use std::sync::Arc;

use serde::{Deserialize, Deserializer, Serialize};
use serde_json::Value;

use crate::types::{
    AuditLogChange, Channel, Guild, Member, Message, MessageSnapshot, PartialApplication, Poll,
    Relationship, Role, SoundboardSoundId, StickerItem, User,
};

// ==================== Typed Event Structs ====================

/// READY event data - sent when the gateway connection is established
#[derive(Debug, Clone, Deserialize)]
pub struct ReadyEvent {
    /// Gateway protocol version
    pub v: u8,
    /// Current user data
    pub user: User,
    /// List of relationships (friends, blocked, pending)
    #[serde(default)]
    pub relationships: Vec<Relationship>,
    /// Session ID for resuming
    pub session_id: String,
    /// URL for resuming the gateway connection
    #[serde(default)]
    pub resume_gateway_url: Option<String>,
    /// Private channels (DMs)
    #[serde(default)]
    pub private_channels: Vec<Value>,
    /// Guild data
    #[serde(default)]
    pub guilds: Vec<Value>,
    /// Partial application object with id and flags (present for bot accounts)
    #[serde(default)]
    pub application: Option<PartialApplication>,
    /// The statuses of the user's friends, without `guild_id`, when READY
    /// carries them, as it does for IDENTIFY capabilities 0. With the default
    /// capabilities they come in READY_SUPPLEMENTAL's `merged_presences`
    /// instead. Later, only guildless PRESENCE_UPDATEs change them, and those
    /// cover few friends for a long time. An entry that does not parse is
    /// left out.
    #[serde(default, deserialize_with = "skip_unparsable")]
    pub presences: Vec<PresenceUpdateEvent>,
    /// The user's per-guild notification settings (mutes, opt-ins), as
    /// received. USER_GUILD_SETTINGS_UPDATE carries later changes.
    #[serde(default)]
    pub user_guild_settings: Option<Value>,
    /// Where the user has read up to in each channel (user sessions). `None`
    /// when READY has none, or when it does not parse, which is logged rather
    /// than failing READY.
    #[serde(default, deserialize_with = "read_state_or_none")]
    pub read_state: Option<ReadState>,
}

/// READY's `read_state`: where the user has read up to, per channel.
///
/// With the default capabilities (bit 2, VERSIONED_READ_STATES) Discord sends
/// `{ version, partial, entries }`. Without it, it sends the entries alone,
/// which read here as `version` `None` and `partial` false.
#[derive(Debug, Clone, Default, Deserialize)]
#[serde(from = "ReadStateWire")]
pub struct ReadState {
    /// The read-state version, as MESSAGE_ACK's `version` counts it.
    pub version: Option<u64>,
    /// Whether `entries` holds only some of the read states.
    pub partial: bool,
    pub entries: Vec<ReadStateEntry>,
}

/// The two wire shapes of [`ReadState`].
#[derive(Deserialize)]
#[serde(untagged)]
enum ReadStateWire {
    Entries(#[serde(deserialize_with = "skip_unparsable")] Vec<ReadStateEntry>),
    Versioned {
        #[serde(default)]
        version: Option<u64>,
        #[serde(default)]
        partial: bool,
        #[serde(default, deserialize_with = "skip_unparsable")]
        entries: Vec<ReadStateEntry>,
    },
}

impl From<ReadStateWire> for ReadState {
    fn from(wire: ReadStateWire) -> Self {
        match wire {
            ReadStateWire::Entries(entries) => Self {
                version: None,
                partial: false,
                entries,
            },
            ReadStateWire::Versioned {
                version,
                partial,
                entries,
            } => Self {
                version,
                partial,
                entries,
            },
        }
    }
}

/// One entry of [`ReadState`]. An entry that does not parse, such as one
/// with no `id`, is left out of [`ReadState::entries`].
#[derive(Debug, Clone, Deserialize)]
pub struct ReadStateEntry {
    /// The channel's id; for a `read_state_type` other than 0, the id of what
    /// that read state tracks.
    pub id: String,
    /// 0 for a channel. Versioned read states also track other things, such
    /// as guild events, under other values.
    #[serde(default)]
    pub read_state_type: u8,
    /// The last message read in the channel; `None` when none was, which
    /// Discord may also send as `0`.
    #[serde(default, deserialize_with = "snowflake_or_none")]
    pub last_message_id: Option<String>,
    /// Unread mentions in the channel; for a DM, unread messages.
    #[serde(default)]
    pub mention_count: u32,
}

/// Reads READY's `read_state`, or `None` with a warning when it does not
/// parse: an unexpected read-state shape must not cost the whole READY.
fn read_state_or_none<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<ReadState>, D::Error> {
    let Some(value) = Option::<Value>::deserialize(deserializer)? else {
        return Ok(None);
    };
    match serde_json::from_value(value) {
        Ok(read_state) => Ok(Some(read_state)),
        Err(error) => {
            tracing::warn!(error = %error, "READY read_state did not parse; left out");
            Ok(None)
        }
    }
}

/// Reads a list, leaving out the entries that do not parse as `T`, with a
/// warning: one entry of an unexpected shape must not cost the others.
fn skip_unparsable<'de, D, T>(deserializer: D) -> Result<Vec<T>, D::Error>
where
    D: Deserializer<'de>,
    T: serde::de::DeserializeOwned,
{
    let values = Option::<Vec<Value>>::deserialize(deserializer)?.unwrap_or_default();
    let total = values.len();
    let parsed: Vec<T> = values
        .into_iter()
        .filter_map(|value| serde_json::from_value(value).ok())
        .collect();
    if parsed.len() < total {
        tracing::warn!(
            skipped = total - parsed.len(),
            total,
            "List entries that did not parse were left out"
        );
    }
    Ok(parsed)
}

/// Reads a snowflake sent as a string or an integer. `0`, `null` and any
/// other value read as `None`.
fn snowflake_or_none<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(match Option::<Value>::deserialize(deserializer)? {
        Some(Value::String(id)) => Some(id),
        Some(Value::Number(id)) => id.as_u64().filter(|&id| id != 0).map(|id| id.to_string()),
        _ => None,
    })
}

/// RESUMED event data — sent after a successful session resume.
///
/// Discord sends an empty `d` for this event; the struct exists so handlers
/// can pattern-match on `TypedEvent::Resumed`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ResumedEvent {}

/// MESSAGE_CREATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct MessageCreateEvent {
    #[serde(flatten)]
    pub message: Message,
}

/// MESSAGE_UPDATE event data.
///
/// Discord sends the whole edited message, which `message` holds with every
/// field a [`Message`] has (type, flags, components, thread, reference, ...).
/// An update without the fields a whole message requires, such as an embed
/// added to a link, still parses: then `message` is `None` and only the
/// fields below say what changed. Parse it through [`Deserialize`]; the
/// inherent `MessageUpdateEvent::deserialize` reads the fields below only.
#[derive(Debug, Clone, Deserialize)]
// Derives the field parse as an inherent `deserialize`, which the
// `Deserialize` impl below runs when the whole-message parse fails.
#[serde(remote = "Self")]
pub struct MessageUpdateEvent {
    pub id: String,
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub edited_timestamp: Option<String>,
    #[serde(default)]
    pub author: Option<User>,
    #[serde(default)]
    pub embeds: Vec<Value>,
    #[serde(default)]
    pub attachments: Vec<Value>,
    #[serde(default)]
    pub components: Vec<Value>,
    #[serde(default)]
    pub sticker_items: Option<Vec<StickerItem>>,
    #[serde(default)]
    pub poll: Option<Poll>,
    /// A forward's copy of its source message.
    #[serde(default)]
    pub message_snapshots: Option<Vec<MessageSnapshot>>,
    /// The whole message, when the update carries one.
    #[serde(skip)]
    pub message: Option<Box<Message>>,
    /// The version of the message this update replaced in the cache, when the
    /// cache held it, from [`DispatchEvent::cached_message`](crate::DispatchEvent::cached_message).
    /// Filled in by the handlers of [`DiscordUser`](crate::DiscordUser); a
    /// parse of the payload alone leaves it `None`.
    #[serde(skip)]
    pub old_message: Option<Arc<Message>>,
}

impl<'de> Deserialize<'de> for MessageUpdateEvent {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Value::deserialize(deserializer)?;
        let Ok(message) = Message::deserialize(&value) else {
            return MessageUpdateEvent::deserialize(&value).map_err(serde::de::Error::custom);
        };
        // The fields come from the whole message, which is parsed once.
        let list = |key: &str| value[key].as_array().cloned().unwrap_or_default();
        Ok(Self {
            id: message.id.clone(),
            channel_id: message.channel_id.clone(),
            guild_id: message.guild_id.clone(),
            content: Some(message.content.clone()),
            edited_timestamp: message.edited_timestamp.clone(),
            author: Some(message.author.clone()),
            embeds: list("embeds"),
            attachments: list("attachments"),
            components: message.components.clone(),
            sticker_items: message.sticker_items.clone(),
            poll: message.poll.clone(),
            message_snapshots: message.message_snapshots.clone(),
            message: Some(Box::new(message)),
            old_message: None,
        })
    }
}

/// MESSAGE_DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct MessageDeleteEvent {
    pub id: String,
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    /// The deleted message, when the cache held it, from
    /// [`DispatchEvent::cached_message`](crate::DispatchEvent::cached_message).
    /// Filled in by the handlers of [`DiscordUser`](crate::DiscordUser); a
    /// parse of the payload alone leaves it `None`.
    #[serde(skip)]
    pub message: Option<Arc<Message>>,
}

/// TYPING_START event data
#[derive(Debug, Clone, Deserialize)]
pub struct TypingStartEvent {
    pub user_id: String,
    pub channel_id: String,
    pub timestamp: u64,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub member: Option<Member>,
}

/// RELATIONSHIP_ADD event data
#[derive(Debug, Clone, Deserialize)]
pub struct RelationshipAddEvent {
    #[serde(flatten)]
    pub relationship: Relationship,
}

/// RELATIONSHIP_REMOVE event data
#[derive(Debug, Clone, Deserialize)]
pub struct RelationshipRemoveEvent {
    pub id: String,
    #[serde(rename = "type")]
    pub relationship_type: u8,
    #[serde(default)]
    pub nickname: Option<String>,
}

/// PRESENCE_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct PresenceUpdateEvent {
    pub user: PresenceUser,
    pub status: String,
    #[serde(default)]
    pub client_status: Option<ClientStatus>,
    #[serde(default)]
    pub activities: Vec<Activity>,
    #[serde(default)]
    pub guild_id: Option<String>,
}

/// Minimal user data in presence updates
#[derive(Debug, Clone, Deserialize)]
pub struct PresenceUser {
    pub id: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub global_name: Option<String>,
    #[serde(default)]
    pub avatar: Option<String>,
}

/// Client status per platform
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ClientStatus {
    #[serde(default)]
    pub desktop: Option<String>,
    #[serde(default)]
    pub mobile: Option<String>,
    #[serde(default)]
    pub web: Option<String>,
}

/// User activity
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct Activity {
    pub name: String,
    #[serde(rename = "type")]
    pub activity_type: u8,
    #[serde(default)]
    pub state: Option<String>,
    #[serde(default)]
    pub details: Option<String>,
    #[serde(default)]
    pub url: Option<String>,
}

/// GUILD_MEMBER_ADD event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildMemberAddEvent {
    pub guild_id: String,
    #[serde(flatten)]
    pub member: Member,
}

/// GUILD_MEMBER_REMOVE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildMemberRemoveEvent {
    pub guild_id: String,
    pub user: User,
}

/// GUILD_MEMBER_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildMemberUpdateEvent {
    pub guild_id: String,
    pub user: User,
    #[serde(default)]
    pub nick: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
    #[serde(default)]
    pub joined_at: Option<String>,
    #[serde(default)]
    pub premium_since: Option<String>,
    #[serde(default)]
    pub pending: bool,
    #[serde(default)]
    pub communication_disabled_until: Option<String>,
}

/// MESSAGE_REACTION_ADD event data
#[derive(Debug, Clone, Deserialize)]
pub struct MessageReactionAddEvent {
    pub user_id: String,
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub member: Option<Member>,
    pub emoji: ReactionEmoji,
    #[serde(default)]
    pub burst: bool,
}

/// MESSAGE_REACTION_ADD_MANY event data: reactions added to one message in
/// quick succession, batched into one event.
///
/// With the DEBOUNCE_MESSAGE_REACTIONS capability, which the default
/// capabilities include, Discord sends this instead of a
/// MESSAGE_REACTION_ADD per reaction.
#[derive(Debug, Clone, Deserialize)]
pub struct MessageReactionAddManyEvent {
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub reactions: Vec<DebouncedReaction>,
}

/// The users who reacted with one emoji, in a [`MessageReactionAddManyEvent`].
#[derive(Debug, Clone, Deserialize)]
pub struct DebouncedReaction {
    pub users: Vec<String>,
    pub emoji: ReactionEmoji,
}

/// MESSAGE_REACTION_REMOVE event data
#[derive(Debug, Clone, Deserialize)]
pub struct MessageReactionRemoveEvent {
    pub user_id: String,
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub emoji: ReactionEmoji,
}

/// Emoji data in reactions
#[derive(Debug, Clone, Deserialize)]
pub struct ReactionEmoji {
    #[serde(default)]
    pub id: Option<String>,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(default)]
    pub animated: bool,
}

/// VOICE_STATE_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct VoiceStateUpdateEvent {
    pub user_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    pub session_id: String,
    #[serde(default)]
    pub deaf: bool,
    #[serde(default)]
    pub mute: bool,
    #[serde(default)]
    pub self_deaf: bool,
    #[serde(default)]
    pub self_mute: bool,
    #[serde(default)]
    pub self_video: bool,
    #[serde(default)]
    pub suppress: bool,
    #[serde(default)]
    pub member: Option<Member>,
}

/// CHANNEL_CREATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ChannelCreateEvent {
    #[serde(flatten)]
    pub channel: Channel,
}

/// CHANNEL_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ChannelUpdateEvent {
    #[serde(flatten)]
    pub channel: Channel,
}

/// CHANNEL_DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ChannelDeleteEvent {
    #[serde(flatten)]
    pub channel: Channel,
}

/// GUILD_CREATE event data - sent when joining a guild or when guild becomes
/// available
#[derive(Debug, Clone, Deserialize)]
pub struct GuildCreateEvent {
    #[serde(flatten)]
    pub guild: Guild,
}

/// GUILD_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildUpdateEvent {
    #[serde(flatten)]
    pub guild: Guild,
}

/// GUILD_DELETE event data - sent when leaving/kicked from guild or guild
/// becomes unavailable
#[derive(Debug, Clone, Deserialize)]
pub struct GuildDeleteEvent {
    pub id: String,
    #[serde(default)]
    pub unavailable: bool,
}

/// USER_UPDATE event data - sent when current user's properties change
#[derive(Debug, Clone, Deserialize)]
pub struct UserUpdateEvent {
    #[serde(flatten)]
    pub user: User,
}

/// INTERACTION_CREATE event data - sent when user interacts with application
/// commands, message components, or modal submissions.
///
/// Mirrors Discord's [Interaction](https://discord.com/developers/docs/interactions/receiving-and-responding#interaction-object)
/// object. The [`Interaction`] type alias points at this struct so consumers
/// can refer to either name.
///
/// A user-account session gets only `id` and `nonce` for an interaction it
/// created, so there `application_id` is empty, `interaction_type` is 0 and
/// every optional field is `None`.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InteractionCreateEvent {
    pub id: String,
    #[serde(default)]
    pub application_id: String,
    #[serde(rename = "type", default)]
    pub interaction_type: u8,
    /// The nonce the user client sent with the interaction; user sessions only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub nonce: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub data: Option<InteractionData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel: Option<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channel_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub member: Option<Member>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub user: Option<User>,
    #[serde(default)]
    pub token: String,
    #[serde(default)]
    pub version: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub message: Option<Message>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_permissions: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild_locale: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entitlements: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub authorizing_integration_owners: Option<std::collections::HashMap<String, String>>,
    /// Interaction context type (`InteractionContextType`):
    /// 0 = GUILD, 1 = BOT_DM, 2 = PRIVATE_CHANNEL.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub context: Option<u8>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachment_size_limit: Option<u64>,
}

/// Type alias mirroring Discord's `Interaction` object terminology.
///
/// `InteractionCreateEvent` and `Interaction` are the same struct — the alias
/// exists so consumers can refer to the type by either name.
pub type Interaction = InteractionCreateEvent;

/// INTERACTION_SUCCESS event data: an interaction this user session created
/// succeeded. User sessions only.
#[derive(Debug, Clone, Deserialize)]
pub struct InteractionSuccessEvent {
    /// The interaction's id, as in its INTERACTION_CREATE.
    pub id: String,
    /// The nonce the client sent with the interaction.
    #[serde(default)]
    pub nonce: Option<String>,
}

/// INTERACTION_FAILURE event data: an interaction this user session created
/// failed. User sessions only.
#[derive(Debug, Clone, Deserialize)]
pub struct InteractionFailureEvent {
    /// The interaction's id, as in its INTERACTION_CREATE.
    pub id: String,
    /// The nonce the client sent with the interaction.
    #[serde(default)]
    pub nonce: Option<String>,
    /// Why it failed: 1 unknown, 2 timed out, 3 and up an activity that
    /// could not be launched.
    #[serde(default)]
    pub reason_code: Option<u32>,
}

/// Inner `data` payload of an interaction.
///
/// Discord doesn't tag this field directly — its shape is dictated by the
/// parent interaction's `type`. We deserialize it via `#[serde(untagged)]`
/// which tries each variant in order and picks the first that matches.
/// `ApplicationCommandData` is tried first because it has the most
/// distinguishing required fields (`id` + `name` + `type`).
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(untagged)]
pub enum InteractionData {
    /// `APPLICATION_COMMAND` (type 2) and autocomplete (type 4) payloads.
    ApplicationCommand(ApplicationCommandData),
    /// `MESSAGE_COMPONENT` (type 3) payloads — buttons, selects, etc.
    MessageComponent(MessageComponentData),
    /// `MODAL_SUBMIT` (type 5) payloads.
    ModalSubmit(ModalSubmitData),
}

/// Application-command interaction data (slash commands, user/message
/// commands, autocomplete).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApplicationCommandData {
    pub id: String,
    pub name: String,
    #[serde(rename = "type")]
    pub command_type: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<ResolvedData>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub options: Option<Vec<Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub guild_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub target_id: Option<String>,
}

/// Message-component interaction data (buttons, select menus).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct MessageComponentData {
    pub custom_id: String,
    pub component_type: u8,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub values: Option<Vec<String>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<ResolvedData>,
}

/// Modal-submit interaction data.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ModalSubmitData {
    pub custom_id: String,
    pub components: Vec<Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub resolved: Option<ResolvedData>,
}

/// Resolved entities referenced by snowflake IDs in interaction options /
/// component values. Discord pre-fetches these so handlers don't need extra
/// REST calls. Members / roles / channels / attachments are kept as raw
/// JSON for now — promote them as proper types when callers need it.
#[derive(Debug, Clone, Serialize, Deserialize, Default)]
pub struct ResolvedData {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub users: Option<std::collections::HashMap<String, User>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub members: Option<std::collections::HashMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub roles: Option<std::collections::HashMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub channels: Option<std::collections::HashMap<String, Value>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub messages: Option<std::collections::HashMap<String, Message>>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub attachments: Option<std::collections::HashMap<String, Value>>,
}

/// MESSAGE_REACTION_REMOVE_ALL event data — all reactions removed from a
/// message
#[derive(Debug, Clone, Deserialize)]
pub struct MessageReactionRemoveAllEvent {
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
}

/// MESSAGE_REACTION_REMOVE_EMOJI event data — all reactions of a specific emoji
/// removed
#[derive(Debug, Clone, Deserialize)]
pub struct MessageReactionRemoveEmojiEvent {
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub emoji: ReactionEmoji,
}

/// MESSAGE_DELETE_BULK event data — multiple messages deleted at once
#[derive(Debug, Clone, Deserialize)]
pub struct MessageDeleteBulkEvent {
    pub ids: Vec<String>,
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
}

/// GUILD_ROLE_CREATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildRoleCreateEvent {
    pub guild_id: String,
    pub role: Role,
}

/// GUILD_ROLE_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildRoleUpdateEvent {
    pub guild_id: String,
    pub role: Role,
}

/// GUILD_ROLE_DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildRoleDeleteEvent {
    pub guild_id: String,
    pub role_id: String,
}

/// GUILD_BAN_ADD event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildBanAddEvent {
    pub guild_id: String,
    pub user: User,
}

/// GUILD_BAN_REMOVE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildBanRemoveEvent {
    pub guild_id: String,
    pub user: User,
}

/// THREAD_CREATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadCreateEvent {
    #[serde(flatten)]
    pub channel: Channel,
}

/// THREAD_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadUpdateEvent {
    #[serde(flatten)]
    pub channel: Channel,
}

/// THREAD_DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadDeleteEvent {
    pub id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub parent_id: Option<String>,
    #[serde(rename = "type", default)]
    pub channel_type: u8,
}

/// THREAD_LIST_SYNC event data — sent when gaining access to a channel with
/// active threads
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadListSyncEvent {
    pub guild_id: String,
    #[serde(default)]
    pub channel_ids: Vec<String>,
    #[serde(default)]
    pub threads: Vec<Channel>,
    #[serde(default)]
    pub members: Vec<Value>,
}

/// THREAD_MEMBER_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadMemberUpdateEvent {
    pub id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub join_timestamp: Option<String>,
    #[serde(default)]
    pub flags: u64,
}

/// VOICE_SERVER_UPDATE event data — provides voice connection credentials
#[derive(Debug, Clone, Deserialize)]
pub struct VoiceServerUpdateEvent {
    pub token: String,
    pub guild_id: String,
    /// Voice server WebSocket endpoint (may be null during voice region
    /// migration)
    pub endpoint: Option<String>,
}

/// WEBHOOK_UPDATE event data — fired when webhooks are created/modified/deleted
/// in a channel
#[derive(Debug, Clone, Deserialize)]
pub struct WebhookUpdateEvent {
    pub guild_id: String,
    pub channel_id: String,
}

/// GUILD_AUDIT_LOG_ENTRY_CREATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildAuditLogEntryCreateEvent {
    pub guild_id: String,
    /// Action type (see Discord docs for numeric values)
    pub action_type: u32,
    pub id: String,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(default)]
    pub target_id: Option<String>,
    #[serde(default)]
    pub changes: Vec<AuditLogChange>,
    #[serde(default)]
    pub options: Option<serde_json::Value>,
    #[serde(default)]
    pub reason: Option<String>,
}

/// AUTO_MODERATION_RULE_CREATE / UPDATE / DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct AutoModerationRuleEvent {
    pub id: String,
    pub guild_id: String,
    pub name: String,
    pub creator_id: String,
    pub event_type: u8,
    pub trigger_type: u8,
    pub enabled: bool,
    #[serde(default)]
    pub exempt_roles: Vec<String>,
    #[serde(default)]
    pub exempt_channels: Vec<String>,
}

/// AUTO_MODERATION_ACTION_EXECUTION event data
#[derive(Debug, Clone, Deserialize)]
pub struct AutoModerationActionExecutionEvent {
    pub guild_id: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    pub user_id: String,
    pub rule_id: String,
    pub rule_trigger_type: u8,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub content: Option<String>,
    #[serde(default)]
    pub matched_keyword: Option<String>,
    #[serde(default)]
    pub matched_content: Option<String>,
}

/// STAGE_INSTANCE_CREATE / UPDATE / DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct StageInstanceEvent {
    pub id: String,
    pub guild_id: String,
    pub channel_id: String,
    pub topic: String,
    /// Privacy level: 1=PUBLIC, 2=GUILD_ONLY
    pub privacy_level: u8,
    #[serde(default)]
    pub discoverable_disabled: bool,
    #[serde(default)]
    pub guild_scheduled_event_id: Option<String>,
}

/// GUILD_SCHEDULED_EVENT_CREATE / UPDATE / DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildScheduledEventEvent {
    pub id: String,
    pub guild_id: String,
    #[serde(default)]
    pub channel_id: Option<String>,
    #[serde(default)]
    pub creator_id: Option<String>,
    pub name: String,
    #[serde(default)]
    pub description: Option<String>,
    pub scheduled_start_time: String,
    #[serde(default)]
    pub scheduled_end_time: Option<String>,
    pub privacy_level: u8,
    pub status: u8,
    pub entity_type: u8,
    #[serde(default)]
    pub entity_id: Option<String>,
    #[serde(default)]
    pub user_count: Option<u32>,
    #[serde(default)]
    pub image: Option<String>,
}

/// GUILD_SCHEDULED_EVENT_USER_ADD / USER_REMOVE event data
#[derive(Debug, Clone, Deserialize)]
pub struct GuildScheduledEventUserEvent {
    pub guild_scheduled_event_id: String,
    pub user_id: String,
    pub guild_id: String,
}

/// SOUNDBOARD_SOUND_CREATE / UPDATE / DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct SoundboardSoundEvent {
    pub sound_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub name: String,
    pub volume: f64,
    #[serde(default)]
    pub emoji_id: Option<String>,
    #[serde(default)]
    pub emoji_name: Option<String>,
    #[serde(default)]
    pub available: bool,
}

/// CHANNEL_PINS_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ChannelPinsUpdateEvent {
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub last_pin_timestamp: Option<String>,
}

/// GUILD_MEMBERS_CHUNK event data — response to a `Request Guild Members`
/// gateway command. Members are streamed in chunks of up to 1000.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildMembersChunkEvent {
    pub guild_id: String,
    #[serde(default)]
    pub members: Vec<Member>,
    pub chunk_index: u32,
    pub chunk_count: u32,
    #[serde(default)]
    pub not_found: Option<Vec<String>>,
    #[serde(default)]
    pub presences: Option<Vec<Value>>,
    #[serde(default)]
    pub nonce: Option<String>,
}

/// MESSAGE_POLL_VOTE_ADD event data — a user voted on a poll
#[derive(Debug, Clone, Deserialize)]
pub struct MessagePollVoteAddEvent {
    pub user_id: String,
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub answer_id: u32,
}

/// MESSAGE_POLL_VOTE_REMOVE event data — a user removed their poll vote
#[derive(Debug, Clone, Deserialize)]
pub struct MessagePollVoteRemoveEvent {
    pub user_id: String,
    pub channel_id: String,
    pub message_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub answer_id: u32,
}

/// ENTITLEMENT_CREATE / UPDATE / DELETE event data — premium subscription /
/// SKU entitlement gained or revoked.
#[derive(Debug, Clone, Deserialize)]
pub struct EntitlementEvent {
    pub id: String,
    pub sku_id: String,
    pub application_id: String,
    #[serde(default)]
    pub user_id: Option<String>,
    #[serde(rename = "type")]
    pub type_: u8,
    #[serde(default)]
    pub deleted: bool,
    #[serde(default)]
    pub starts_at: Option<String>,
    #[serde(default)]
    pub ends_at: Option<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub consumed: Option<bool>,
}

/// INTEGRATION_CREATE / UPDATE / DELETE event data
///
/// First-pass: schema is large and rarely-needed; preserve the raw payload
/// alongside the obvious IDs so consumers can drill in if needed.
#[derive(Debug, Clone, Deserialize)]
pub struct IntegrationEvent {
    pub id: String,
    pub guild_id: String,
    /// Full integration payload (Discord's Integration object).
    #[serde(flatten)]
    pub extra: Value,
}

/// GUILD_SOUNDBOARD_SOUND_CREATE / _UPDATE / _DELETE event data
///
/// Singular soundboard event (a single sound was created/updated/deleted in
/// a guild). Distinct from the older [`SoundboardSoundEvent`].
#[derive(Debug, Clone, Deserialize)]
pub struct GuildSoundboardSoundEvent {
    pub guild_id: String,
    pub sound_id: String,
    /// Remaining fields (name, volume, emoji_id, emoji_name, available, etc).
    #[serde(flatten)]
    pub extra: Value,
}

/// GUILD_SOUNDBOARD_SOUNDS_UPDATE event data — multiple soundboard sounds
/// updated for a guild (plural).
#[derive(Debug, Clone, Deserialize)]
pub struct GuildSoundboardSoundsUpdateEvent {
    pub guild_id: String,
    #[serde(default)]
    pub soundboard_sounds: Vec<Value>,
}

/// SOUNDBOARD_SOUNDS event data — gateway response to opcode 31
/// (Request Soundboard Sounds). Distinct from the singular CRUD events above.
#[derive(Debug, Clone, Deserialize)]
pub struct SoundboardSoundsEvent {
    pub guild_id: String,
    #[serde(default)]
    pub soundboard_sounds: Vec<Value>,
}

/// THREAD_MEMBERS_UPDATE event data — multiple thread members joined or left
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadMembersUpdateEvent {
    pub id: String,
    pub guild_id: String,
    pub member_count: u32,
    #[serde(default)]
    pub added_members: Option<Vec<Value>>,
    #[serde(default)]
    pub removed_member_ids: Option<Vec<String>>,
}

/// GUILD_MEMBER_LIST_UPDATE event data: a page of a guild's member list (the
/// member sidebar). Sent only for the channels a subscription names, see
/// [`Gateway::subscribe_guild`](crate::gateway::Gateway::subscribe_guild)
/// and [`Gateway::request_lazy_guild`](crate::gateway::Gateway::request_lazy_guild).
///
/// `ops` edit the list by index, and a group heading takes an index like a
/// member does.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildMemberListUpdateEvent {
    pub guild_id: String,
    /// The list: `everyone`, or a hash of the permission overwrites of the
    /// channels that share it.
    pub id: String,
    #[serde(default)]
    pub member_count: u64,
    #[serde(default)]
    pub online_count: u64,
    /// The headings of the list, with their member counts.
    #[serde(default)]
    pub groups: Vec<MemberListGroup>,
    #[serde(default)]
    pub ops: Vec<MemberListOp>,
}

/// A heading of a member list: `online`, `offline` or a hoisted role's id.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct MemberListGroup {
    pub id: String,
    #[serde(default)]
    pub count: u64,
}

/// One edit of a member list, tagged by `op` on the wire.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "op", rename_all = "UPPERCASE")]
pub enum MemberListOp {
    /// The items of the index range `[start, end]`, replacing what was there.
    Sync {
        range: [u64; 2],
        #[serde(default)]
        items: Vec<MemberListItem>,
    },
    /// `item` goes in at `index`, moving what follows down.
    Insert { index: u64, item: MemberListItem },
    /// `item` replaces the one at `index`.
    Update { index: u64, item: MemberListItem },
    /// The item at `index` goes, moving what follows up.
    Delete { index: u64 },
    /// Discord no longer sends updates for `[start, end]`: the subscription
    /// stopped covering it.
    Invalidate { range: [u64; 2] },
    /// An op the crate does not model, or one whose fields did not parse, as
    /// received.
    #[serde(untagged)]
    Unknown(Value),
}

/// An entry of a member list.
#[derive(Debug, Clone, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum MemberListItem {
    Group(MemberListGroup),
    Member(Box<MemberListMember>),
    /// An entry the crate does not model, or one that did not parse, as
    /// received.
    #[serde(untagged)]
    Unknown(Value),
}

/// A member row of a member list.
#[derive(Debug, Clone, Deserialize)]
pub struct MemberListMember {
    #[serde(flatten)]
    pub member: Member,
    /// The member's status and activities. For most members of a guild, a
    /// user session learns them only here.
    #[serde(default)]
    pub presence: Option<PresenceUpdateEvent>,
}

/// THREAD_MEMBER_LIST_UPDATE event data: the members of a thread, sent for a
/// thread a subscription names in `thread_member_lists`.
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadMemberListUpdateEvent {
    pub guild_id: String,
    pub thread_id: String,
    #[serde(default)]
    pub members: Vec<ThreadMemberListMember>,
}

/// A member of a thread, as THREAD_MEMBER_LIST_UPDATE lists it.
#[derive(Debug, Clone, Deserialize)]
pub struct ThreadMemberListMember {
    pub user_id: String,
    #[serde(default)]
    pub member: Option<Member>,
    #[serde(default)]
    pub presence: Option<PresenceUpdateEvent>,
}

/// INVITE_CREATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct InviteCreateEvent {
    pub channel_id: String,
    pub code: String,
    pub created_at: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub inviter: Option<User>,
    pub max_age: u32,
    pub max_uses: u32,
    #[serde(default)]
    pub target_type: Option<u8>,
    #[serde(default)]
    pub target_user: Option<User>,
    #[serde(default)]
    pub target_application: Option<Value>,
    #[serde(default)]
    pub temporary: bool,
    #[serde(default)]
    pub uses: u32,
}

/// INVITE_DELETE event data
#[derive(Debug, Clone, Deserialize)]
pub struct InviteDeleteEvent {
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    pub code: String,
}

/// APPLICATION_COMMAND_PERMISSIONS_UPDATE event data
#[derive(Debug, Clone, Deserialize)]
pub struct ApplicationCommandPermissionsUpdateEvent {
    pub id: String,
    pub application_id: String,
    pub guild_id: String,
    #[serde(default)]
    pub permissions: Vec<Value>,
}

/// VOICE_CHANNEL_EFFECT_SEND event data — emoji reaction / soundboard burst
/// in a voice channel.
#[derive(Debug, Clone, Deserialize)]
pub struct VoiceChannelEffectSendEvent {
    pub channel_id: String,
    pub guild_id: String,
    pub user_id: String,
    #[serde(default)]
    pub emoji: Option<Value>,
    #[serde(default)]
    pub animation_type: Option<u8>,
    #[serde(default)]
    pub animation_id: Option<u32>,
    #[serde(default, deserialize_with = "snowflake_or_integer")]
    pub sound_id: Option<String>,
    #[serde(default)]
    pub sound_volume: Option<f64>,
}

/// Reads an ID Discord sends as a snowflake string or, for a default
/// soundboard sound, as a bare integer.
fn snowflake_or_integer<'de, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<String>, D::Error> {
    Ok(Option::<SoundboardSoundId>::deserialize(deserializer)?.map(|id| id.to_string()))
}

/// GUILD_EMOJIS_UPDATE event data — guild's emoji list changed
#[derive(Debug, Clone, Deserialize)]
pub struct GuildEmojisUpdateEvent {
    pub guild_id: String,
    #[serde(default)]
    pub emojis: Vec<Value>,
}

/// GUILD_STICKERS_UPDATE event data — guild's sticker list changed
#[derive(Debug, Clone, Deserialize)]
pub struct GuildStickersUpdateEvent {
    pub guild_id: String,
    #[serde(default)]
    pub stickers: Vec<Value>,
}

/// GUILD_INTEGRATIONS_UPDATE event data — guild's integration list changed
/// (e.g. an integration was added/removed). The full integration list must
/// be re-fetched via REST.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildIntegrationsUpdateEvent {
    pub guild_id: String,
}

/// CALL_CREATE event data — a private/group DM call started.
#[derive(Debug, Clone, Deserialize)]
pub struct CallCreateEvent {
    pub channel_id: String,
    pub message_id: String,
    pub region: String,
    #[serde(default)]
    pub ringing: Vec<String>,
    #[serde(default)]
    pub embedded_activities: Vec<Value>,
    #[serde(default)]
    pub voice_states: Vec<Value>,
}

/// CALL_UPDATE event data — call state changed (region/ringing list).
#[derive(Debug, Clone, Deserialize)]
pub struct CallUpdateEvent {
    pub channel_id: String,
    pub message_id: String,
    pub region: String,
    #[serde(default)]
    pub ringing: Vec<String>,
    #[serde(default)]
    pub guild_id: Option<String>,
}

/// CALL_DELETE event data — call ended.
#[derive(Debug, Clone, Deserialize)]
pub struct CallDeleteEvent {
    pub channel_id: String,
}

/// MESSAGE_ACK event — emitted when the user reads (acknowledges) a message,
/// either manually or implicitly. Drives unread/mention counters.
#[derive(Debug, Clone, Deserialize)]
pub struct MessageAckEvent {
    pub channel_id: String,
    pub message_id: String,
    pub version: u64,
    #[serde(default)]
    pub manual: Option<bool>,
    #[serde(default)]
    pub mention_count: Option<u32>,
    #[serde(default)]
    pub last_viewed: Option<u32>,
    #[serde(default)]
    pub flags: Option<u32>,
    #[serde(default)]
    pub ack_type: Option<u32>,
}

/// CHANNEL_RECIPIENT_ADD / CHANNEL_RECIPIENT_REMOVE event — a user joined or
/// left a group DM. Same payload shape for both directions.
#[derive(Debug, Clone, Deserialize)]
pub struct ChannelRecipientEvent {
    pub channel_id: String,
    pub user: crate::types::user::User,
}

/// NOTIFICATION_CENTER_ITEM_CREATE event — a new entry was added to the
/// in-app Notification Center.
#[derive(Debug, Clone, Deserialize)]
pub struct NotificationCenterItemCreateEvent {
    pub id: String,
    #[serde(rename = "type")]
    pub item_type: String,
    pub body: String,
    pub deeplink: String,
    #[serde(default)]
    pub icon_url: Option<String>,
    #[serde(default)]
    pub icon_name: Option<String>,
    #[serde(default)]
    pub completed: bool,
    #[serde(default)]
    pub acked: bool,
    #[serde(default)]
    pub disable_action: bool,
    #[serde(default)]
    pub is_voice_message: bool,
    #[serde(default)]
    pub bundle_id: Option<String>,
    #[serde(default)]
    pub other_user: Option<Value>,
    #[serde(default)]
    pub application: Option<Value>,
    #[serde(default)]
    pub callout: Option<Value>,
    #[serde(default)]
    pub item_enum: Option<Value>,
    #[serde(default)]
    pub message: Option<Value>,
    #[serde(default)]
    pub message_id: Option<String>,
    #[serde(default)]
    pub message_channel_id: Option<String>,
    #[serde(default)]
    pub message_content: Option<String>,
    #[serde(default)]
    pub message_embed_count: Option<u32>,
    #[serde(default)]
    pub message_attachment_count: Option<u32>,
    #[serde(default)]
    pub message_sticker_count: Option<u32>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub guild_scheduled_event_id: Option<String>,
}

/// REACTION_NOTIFICATION_SENT event — push-notification audit for a reaction.
#[derive(Debug, Clone, Deserialize)]
pub struct ReactionNotificationSentEvent {
    pub route: String,
    pub reactor_user_id: String,
    pub message: Value,
    pub emoji: Value,
}

/// GENERIC_PUSH_NOTIFICATION_SENT event — generic push-notification audit.
#[derive(Debug, Clone, Deserialize)]
pub struct GenericPushNotificationSentEvent {
    #[serde(rename = "type")]
    pub notif_kind: String,
    pub tracking_type: String,
    pub notification_type: String,
    pub title: String,
    pub body: String,
    #[serde(default)]
    pub subtitle: Option<String>,
    pub route: String,
    pub deeplink: String,
    #[serde(default)]
    pub icon: Option<String>,
    #[serde(default)]
    pub channel_id: Option<String>,
    /// Sent as a string, `"1"`; an integer is read too.
    #[serde(default, deserialize_with = "integer_or_string")]
    pub channel_type: Option<u8>,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub message_id: Option<String>,
    /// Sent as a string under `message_type_`; an integer, and the key
    /// `message_type`, are read too.
    #[serde(
        default,
        alias = "message_type_",
        deserialize_with = "integer_or_string"
    )]
    pub message_type: Option<u8>,
    #[serde(default)]
    pub notif_type_id: Option<String>,
    pub user_id: String,
    pub user_username: String,
    #[serde(default)]
    pub user_discriminator: Option<u16>,
    #[serde(default)]
    pub user_avatar: Option<String>,
}

/// Reads an integer sent as a number or, as the push-notification payloads
/// send every scalar, as a decimal string.
fn integer_or_string<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Option<u8>, D::Error> {
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum IntegerOrString {
        Integer(u8),
        String(String),
    }
    match Option::<IntegerOrString>::deserialize(deserializer)? {
        None => Ok(None),
        Some(IntegerOrString::Integer(value)) => Ok(Some(value)),
        Some(IntegerOrString::String(text)) => {
            text.parse().map(Some).map_err(serde::de::Error::custom)
        }
    }
}

/// USER_APPLICATION_IDENTITY_UPDATE event — user-installed app identity
/// (per-app username/avatar override) was edited.
#[derive(Debug, Clone, Deserialize)]
pub struct UserApplicationIdentityUpdateEvent {
    pub application_id: String,
    pub user_id: String,
    #[serde(default)]
    pub username: Option<String>,
    #[serde(default)]
    pub avatar_hash: Option<String>,
    #[serde(default)]
    pub metadata: Option<Value>,
}

/// USER_REQUIRED_ACTION_UPDATE event — current user must take an action
/// (e.g. verify email). `required_action` may be null to clear.
#[derive(Debug, Clone, Deserialize)]
pub struct UserRequiredActionUpdateEvent {
    #[serde(default)]
    pub required_action: Option<String>,
}

/// DM_SETTINGS_UPSELL_SHOW event — Nitro / DM upsell prompt signal.
#[derive(Debug, Clone, Deserialize)]
pub struct DmSettingsUpsellShowEvent {
    pub guild_id: String,
    #[serde(flatten)]
    pub extra: Value,
}

/// GUILD_APPLICATION_COMMAND_INDEX_UPDATE event — slash-command index
/// refresh signal for a guild.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildApplicationCommandIndexUpdateEvent {
    pub guild_id: String,
    #[serde(default)]
    pub version: i64,
    #[serde(default)]
    pub bot_users: Vec<String>,
    #[serde(default)]
    pub application_command_counts: std::collections::HashMap<String, i64>,
    #[serde(flatten)]
    pub extra: Value,
}

/// GUILD_APPLIED_BOOSTS_UPDATE event — server boost application changed.
/// Payload is a single applied-boost record.
#[derive(Debug, Clone, Deserialize)]
pub struct GuildAppliedBoostsUpdateEvent {
    pub id: String,
    pub guild_id: String,
    pub user_id: String,
    #[serde(default)]
    pub ends_at: Option<String>,
    #[serde(default)]
    pub pause_ends_at: Option<String>,
    #[serde(default)]
    pub ended: bool,
    #[serde(flatten)]
    pub extra: Value,
}

/// SESSIONS_REPLACE event data — replaces the full list of sessions for the
/// current user across all connected clients (other devices/browsers signed
/// into the same account). Dispatched whenever that set changes.
///
/// The gateway sends `d` as a bare JSON array; this newtype wraps it so it
/// can be deserialized as a typed event payload.
#[derive(Debug, Clone, Deserialize)]
#[serde(transparent)]
pub struct SessionsReplaceEvent {
    /// Full replacement list of active sessions for the current user.
    pub sessions: Vec<crate::types::Session>,
}

/// CONTENT_INVENTORY_INBOX_STALE event data — signals the user's
/// content-inventory inbox cache is stale and should be refetched via REST.
/// Payload is intentionally minimal; Discord may send it empty or with a
/// `last_viewed` marker (days since Unix epoch).
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ContentInventoryInboxStaleEvent {
    #[serde(default)]
    pub last_viewed: Option<i64>,
}

/// READY_SUPPLEMENTAL event data — sent immediately after READY with bulk
/// state. Sub-shapes are large and evolve frequently, so inner fields are
/// kept as raw `Value`.
#[derive(Debug, Clone, Deserialize, Default)]
pub struct ReadySupplementalEvent {
    /// Merged presence data: typically `{ friends: [...], guilds: [[...], ...] }`.
    #[serde(default)]
    pub merged_presences: Option<Value>,
    /// Merged member arrays — one inner array per guild (parallel to `guilds`).
    #[serde(default)]
    pub merged_members: Vec<Value>,
    /// Per-guild supplemental data (voice_states, embedded_activities, threads, ...).
    #[serde(default)]
    pub guilds: Vec<Value>,
    /// Disclosed feature flags / opt-in disclosures.
    #[serde(default)]
    pub disclose: Vec<Value>,
    /// Lazy-loaded private channel hints.
    #[serde(default)]
    pub lazy_private_channels: Vec<Value>,
    /// Optional outstanding game invites.
    #[serde(default)]
    pub game_invites: Option<Value>,
    /// Optional top-level voice state list.
    #[serde(default)]
    pub voice_states: Option<Value>,
    /// Forward-compatible catchall.
    #[serde(flatten)]
    pub extra: Value,
}

/// USER_SETTINGS_PROTO_UPDATE event data — sent when the user's settings
/// proto is updated. The `proto` payload is a base64-encoded protobuf whose
/// schema depends on `settings.type`.
#[derive(Debug, Clone, Deserialize)]
pub struct UserSettingsProtoUpdateEvent {
    pub settings: UserSettingsProtoData,
    #[serde(default)]
    pub partial: bool,
}

/// Inner `settings` object for [`UserSettingsProtoUpdateEvent`].
///
/// `settings_type`: 1 = PreloadedUserSettings, 2 = FrecencyAndFavoritesSettings,
/// 3 = TestSettings.
#[derive(Debug, Clone, Deserialize)]
pub struct UserSettingsProtoData {
    #[serde(rename = "type")]
    pub settings_type: u8,
    /// Base64-encoded protobuf bytes.
    pub proto: String,
}

/// CONVERSATION_SUMMARY_UPDATE event data — Discord's auto-generated
/// conversation summaries for active text channels were updated.
#[derive(Debug, Clone, Deserialize)]
pub struct ConversationSummaryUpdateEvent {
    pub channel_id: String,
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub summaries: Vec<ConversationSummary>,
}

/// One conversation summary inside [`ConversationSummaryUpdateEvent`].
#[derive(Debug, Clone, Deserialize)]
pub struct ConversationSummary {
    pub id: String,
    #[serde(default)]
    pub topic: Option<String>,
    #[serde(default)]
    pub summ_short: Option<String>,
    #[serde(default)]
    pub summary: Option<String>,
    #[serde(default)]
    pub message_ids: Vec<String>,
    #[serde(default)]
    pub people: Vec<String>,
    #[serde(rename = "unsafe", default)]
    pub unsafe_: Option<bool>,
    #[serde(default)]
    pub start_id: Option<String>,
    #[serde(default)]
    pub end_id: Option<String>,
    #[serde(default)]
    pub count: Option<u32>,
    #[serde(rename = "type", default)]
    pub summary_type: Option<u8>,
    #[serde(default)]
    pub source: Option<u8>,
}

/// EMBEDDED_ACTIVITY_UPDATE_V2 event data — an embedded activity instance
/// was created, updated or deleted. The payload is the instance itself.
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedActivityUpdateV2Event {
    pub application_id: String,
    pub instance_id: String,
    /// Unique ID of the instance within its channel.
    #[serde(default)]
    pub composite_instance_id: Option<String>,
    #[serde(default)]
    pub launch_id: Option<String>,
    pub location: EmbeddedActivityLocation,
    #[serde(default)]
    pub participants: Vec<EmbeddedActivityParticipant>,
}

/// Where an embedded activity instance runs.
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedActivityLocation {
    pub id: String,
    /// `"gc"` for a guild channel, `"pc"` for a private channel.
    pub kind: String,
    pub channel_id: String,
    /// `None` for an activity in a private channel.
    #[serde(default)]
    pub guild_id: Option<String>,
}

/// A user taking part in an embedded activity instance.
#[derive(Debug, Clone, Deserialize)]
pub struct EmbeddedActivityParticipant {
    pub user_id: String,
    /// Present when the activity runs in a guild.
    #[serde(default)]
    pub member: Option<Member>,
    #[serde(default)]
    pub session_id: Option<String>,
    #[serde(default)]
    pub nonce: Option<String>,
}

/// CHANNEL_INFO event data — sent in response to opcode 43 (Request Channel
/// Info). Carries ephemeral per-channel data (voice status, voice start time)
/// for channels in a guild.
#[derive(Debug, Clone, Deserialize)]
pub struct ChannelInfoEvent {
    pub guild_id: String,
    #[serde(default)]
    pub channels: Vec<ChannelInfoChannel>,
}

/// One channel's ephemeral data inside [`ChannelInfoEvent`].
#[derive(Debug, Clone, Deserialize)]
pub struct ChannelInfoChannel {
    pub id: String,
    /// Voice channel status string (nullable, optional).
    #[serde(default)]
    pub status: Option<String>,
    /// Unix timestamp (in seconds) of when the voice session started
    /// (nullable, optional).
    #[serde(default)]
    pub voice_start_time: Option<i64>,
}

/// VOICE_CHANNEL_STATUS_UPDATE event — voice channel status string changed.
#[derive(Debug, Clone, Deserialize)]
pub struct VoiceChannelStatusUpdateEvent {
    pub id: String,
    pub guild_id: String,
    #[serde(default)]
    pub status: Option<String>,
}

/// VOICE_CHANNEL_START_TIME_UPDATE event — voice session start timestamp
/// changed for a voice channel.
#[derive(Debug, Clone, Deserialize)]
pub struct VoiceChannelStartTimeUpdateEvent {
    pub id: String,
    pub guild_id: String,
    #[serde(default)]
    pub voice_start_time: Option<i64>,
}

/// SUBSCRIPTION_CREATE / UPDATE / DELETE event data
///
/// First-pass: full subscription schema kept in `extra` for drill-down.
#[derive(Debug, Clone, Deserialize)]
pub struct SubscriptionEvent {
    pub id: String,
    pub user_id: String,
    #[serde(default)]
    pub sku_ids: Vec<String>,
    /// Remaining fields (status, period_start, period_end, etc).
    #[serde(flatten)]
    pub extra: Value,
}

// ==================== Typed Event Enum ====================

/// Strongly-typed Discord gateway events
#[derive(Debug, Clone)]
pub enum TypedEvent {
    /// Gateway connected and ready
    Ready(ReadyEvent),
    /// Session successfully resumed (after RESUME opcode acknowledged)
    Resumed(ResumedEvent),
    /// A message was created
    MessageCreate(Box<MessageCreateEvent>),
    /// A message was updated
    MessageUpdate(MessageUpdateEvent),
    /// A message was deleted
    MessageDelete(MessageDeleteEvent),
    /// User started typing
    TypingStart(TypingStartEvent),
    /// Relationship added (friend request, etc)
    RelationshipAdd(RelationshipAddEvent),
    /// Relationship removed
    RelationshipRemove(RelationshipRemoveEvent),
    /// User presence changed
    PresenceUpdate(PresenceUpdateEvent),
    /// Member joined a guild
    GuildMemberAdd(GuildMemberAddEvent),
    /// Member left a guild
    GuildMemberRemove(GuildMemberRemoveEvent),
    /// Member updated in a guild
    GuildMemberUpdate(GuildMemberUpdateEvent),
    /// Reaction added to a message
    MessageReactionAdd(MessageReactionAddEvent),
    /// Reactions added to a message in quick succession, batched
    MessageReactionAddMany(MessageReactionAddManyEvent),
    /// Reaction removed from a message
    MessageReactionRemove(MessageReactionRemoveEvent),
    /// All reactions removed from a message
    MessageReactionRemoveAll(MessageReactionRemoveAllEvent),
    /// All reactions of a specific emoji removed from a message
    MessageReactionRemoveEmoji(MessageReactionRemoveEmojiEvent),
    /// Multiple messages deleted at once
    MessageDeleteBulk(MessageDeleteBulkEvent),
    /// Voice state changed
    VoiceStateUpdate(VoiceStateUpdateEvent),
    /// Channel created
    ChannelCreate(ChannelCreateEvent),
    /// Channel updated
    ChannelUpdate(ChannelUpdateEvent),
    /// Channel deleted
    ChannelDelete(ChannelDeleteEvent),
    /// Channel pins updated
    ChannelPinsUpdate(ChannelPinsUpdateEvent),
    /// Guild joined or became available
    GuildCreate(GuildCreateEvent),
    /// Guild updated
    GuildUpdate(GuildUpdateEvent),
    /// Guild left or became unavailable
    GuildDelete(GuildDeleteEvent),
    /// Guild role created
    GuildRoleCreate(GuildRoleCreateEvent),
    /// Guild role updated
    GuildRoleUpdate(GuildRoleUpdateEvent),
    /// Guild role deleted
    GuildRoleDelete(GuildRoleDeleteEvent),
    /// User banned from guild
    GuildBanAdd(GuildBanAddEvent),
    /// User unbanned from guild
    GuildBanRemove(GuildBanRemoveEvent),
    /// Current user updated
    UserUpdate(UserUpdateEvent),
    /// Interaction received
    InteractionCreate(Box<InteractionCreateEvent>),
    /// An interaction this user session created succeeded
    InteractionSuccess(InteractionSuccessEvent),
    /// An interaction this user session created failed
    InteractionFailure(InteractionFailureEvent),
    /// Thread created
    ThreadCreate(ThreadCreateEvent),
    /// Thread updated
    ThreadUpdate(ThreadUpdateEvent),
    /// Thread deleted
    ThreadDelete(ThreadDeleteEvent),
    /// Thread list synced
    ThreadListSync(ThreadListSyncEvent),
    /// Thread member updated
    ThreadMemberUpdate(ThreadMemberUpdateEvent),
    /// Voice server update (provides voice connection credentials)
    VoiceServerUpdate(VoiceServerUpdateEvent),
    /// Webhooks created/modified/deleted in a channel
    WebhookUpdate(WebhookUpdateEvent),
    /// Audit log entry created
    GuildAuditLogEntryCreate(GuildAuditLogEntryCreateEvent),
    /// Auto-moderation rule created
    AutoModerationRuleCreate(AutoModerationRuleEvent),
    /// Auto-moderation rule updated
    AutoModerationRuleUpdate(AutoModerationRuleEvent),
    /// Auto-moderation rule deleted
    AutoModerationRuleDelete(AutoModerationRuleEvent),
    /// Auto-moderation action executed
    AutoModerationActionExecution(AutoModerationActionExecutionEvent),
    /// Stage instance created
    StageInstanceCreate(StageInstanceEvent),
    /// Stage instance updated
    StageInstanceUpdate(StageInstanceEvent),
    /// Stage instance deleted
    StageInstanceDelete(StageInstanceEvent),
    /// Guild scheduled event created
    GuildScheduledEventCreate(GuildScheduledEventEvent),
    /// Guild scheduled event updated
    GuildScheduledEventUpdate(GuildScheduledEventEvent),
    /// Guild scheduled event deleted
    GuildScheduledEventDelete(GuildScheduledEventEvent),
    /// User subscribed to guild scheduled event
    GuildScheduledEventUserAdd(GuildScheduledEventUserEvent),
    /// User unsubscribed from guild scheduled event
    GuildScheduledEventUserRemove(GuildScheduledEventUserEvent),
    /// Soundboard sound created
    SoundboardSoundCreate(SoundboardSoundEvent),
    /// Soundboard sound updated
    SoundboardSoundUpdate(SoundboardSoundEvent),
    /// Soundboard sound deleted
    SoundboardSoundDelete(SoundboardSoundEvent),
    /// Chunk of guild members in response to a Request Guild Members op
    GuildMembersChunk(Box<GuildMembersChunkEvent>),
    /// Poll vote added
    MessagePollVoteAdd(MessagePollVoteAddEvent),
    /// Poll vote removed
    MessagePollVoteRemove(MessagePollVoteRemoveEvent),
    /// Entitlement created (premium / SKU access granted)
    EntitlementCreate(EntitlementEvent),
    /// Entitlement updated
    EntitlementUpdate(EntitlementEvent),
    /// Entitlement deleted (premium / SKU access revoked)
    EntitlementDelete(EntitlementEvent),
    /// Integration created
    IntegrationCreate(IntegrationEvent),
    /// Integration updated
    IntegrationUpdate(IntegrationEvent),
    /// Integration deleted
    IntegrationDelete(IntegrationEvent),
    /// Guild soundboard sound created (singular CRUD; distinct from
    /// [`TypedEvent::SoundboardSoundCreate`])
    GuildSoundboardSoundCreate(GuildSoundboardSoundEvent),
    /// Guild soundboard sound updated
    GuildSoundboardSoundUpdate(GuildSoundboardSoundEvent),
    /// Guild soundboard sound deleted
    GuildSoundboardSoundDelete(GuildSoundboardSoundEvent),
    /// Multiple soundboard sounds updated for a guild (plural)
    GuildSoundboardSoundsUpdate(GuildSoundboardSoundsUpdateEvent),
    /// Gateway response to a Request Soundboard Sounds (op 31)
    SoundboardSounds(SoundboardSoundsEvent),
    /// Multiple thread members joined or left
    ThreadMembersUpdate(ThreadMembersUpdateEvent),
    /// A page of a guild's member list, for a subscribed channel
    GuildMemberListUpdate(GuildMemberListUpdateEvent),
    /// The members of a subscribed thread
    ThreadMemberListUpdate(ThreadMemberListUpdateEvent),
    /// Invite created
    InviteCreate(InviteCreateEvent),
    /// Invite deleted
    InviteDelete(InviteDeleteEvent),
    /// Application command permissions updated
    ApplicationCommandPermissionsUpdate(ApplicationCommandPermissionsUpdateEvent),
    /// Voice channel effect (emoji reaction / soundboard burst) sent
    VoiceChannelEffectSend(VoiceChannelEffectSendEvent),
    /// Guild's emoji list changed
    GuildEmojisUpdate(GuildEmojisUpdateEvent),
    /// Guild's sticker list changed
    GuildStickersUpdate(GuildStickersUpdateEvent),
    /// Guild's integration list changed
    GuildIntegrationsUpdate(GuildIntegrationsUpdateEvent),
    /// Subscription created
    SubscriptionCreate(SubscriptionEvent),
    /// Subscription updated
    SubscriptionUpdate(SubscriptionEvent),
    /// Subscription deleted
    SubscriptionDelete(SubscriptionEvent),
    /// Channel info — response to opcode 43 (Request Channel Info)
    ChannelInfo(ChannelInfoEvent),
    /// Voice channel status string changed
    VoiceChannelStatusUpdate(VoiceChannelStatusUpdateEvent),
    /// Voice channel start time changed
    VoiceChannelStartTimeUpdate(VoiceChannelStartTimeUpdateEvent),
    /// Full replacement list of the current user's active sessions
    SessionsReplace(SessionsReplaceEvent),
    /// Content-inventory inbox cache was invalidated
    ContentInventoryInboxStale(ContentInventoryInboxStaleEvent),
    /// Bulk lazy state delivered immediately after READY
    ReadySupplemental(Box<ReadySupplementalEvent>),
    /// User's protobuf-encoded settings were updated
    UserSettingsProtoUpdate(UserSettingsProtoUpdateEvent),
    /// The user's notification settings for a guild changed, as received
    UserGuildSettingsUpdate(Value),
    /// Auto-generated conversation summaries were updated for a channel
    ConversationSummaryUpdate(ConversationSummaryUpdateEvent),
    /// Embedded voice-channel activity instance state changed (v2 schema)
    EmbeddedActivityUpdateV2(EmbeddedActivityUpdateV2Event),
    /// DM voice/video call started
    CallCreate(CallCreateEvent),
    /// DM voice/video call state changed
    CallUpdate(CallUpdateEvent),
    /// DM voice/video call ended
    CallDelete(CallDeleteEvent),
    /// User read (acknowledged) a message
    MessageAck(MessageAckEvent),
    /// User joined a group DM
    ChannelRecipientAdd(ChannelRecipientEvent),
    /// User left a group DM
    ChannelRecipientRemove(ChannelRecipientEvent),
    /// New entry added to the in-app Notification Center
    NotificationCenterItemCreate(Box<NotificationCenterItemCreateEvent>),
    /// Push notification dispatched for a reaction
    ReactionNotificationSent(ReactionNotificationSentEvent),
    /// Generic push notification audit
    GenericPushNotificationSent(GenericPushNotificationSentEvent),
    /// Friend / block edge state changed (reuses RelationshipAddEvent shape)
    RelationshipUpdate(RelationshipAddEvent),
    /// User-installed app identity (per-app username/avatar) was edited
    UserApplicationIdentityUpdate(UserApplicationIdentityUpdateEvent),
    /// Account requires action (reverify / etc.)
    UserRequiredActionUpdate(UserRequiredActionUpdateEvent),
    /// Nitro / DM upsell prompt
    DmSettingsUpsellShow(DmSettingsUpsellShowEvent),
    /// Slash-command index refresh signal for a guild
    GuildApplicationCommandIndexUpdate(GuildApplicationCommandIndexUpdateEvent),
    /// Server boost application changed
    GuildAppliedBoostsUpdate(GuildAppliedBoostsUpdateEvent),
    /// Unknown/unhandled event with raw data
    Unknown { event_type: String, data: Value },
}

/// The [`TypedEvent::Unknown`] for a known event whose payload did not parse.
///
/// Logged, since callers cannot tell it from an event this crate does not
/// model: a payload shape change otherwise drops that event type silently.
fn unparsed(event_type: &str, data: Value, error: serde_json::Error) -> TypedEvent {
    tracing::warn!(event_type, error = %error, "Typed event did not parse; delivered as Unknown");
    TypedEvent::Unknown {
        event_type: event_type.to_string(),
        data,
    }
}

impl TypedEvent {
    /// Parse a raw dispatch event into a typed event
    pub fn from_raw(event_type: &str, data: Value) -> Self {
        macro_rules! parse {
            ($variant:ident) => {
                serde_json::from_value(data.clone())
                    .map(TypedEvent::$variant)
                    .unwrap_or_else(|e| unparsed(event_type, data, e))
            };
        }
        match event_type {
            "READY" => parse!(Ready),
            "RESUMED" => TypedEvent::Resumed(ResumedEvent {}),
            "MESSAGE_CREATE" => serde_json::from_value(data.clone())
                .map(|e| TypedEvent::MessageCreate(Box::new(e)))
                .unwrap_or_else(|e| unparsed(event_type, data, e)),
            "MESSAGE_UPDATE" => parse!(MessageUpdate),
            "MESSAGE_DELETE" => parse!(MessageDelete),
            "MESSAGE_DELETE_BULK" => parse!(MessageDeleteBulk),
            "TYPING_START" => parse!(TypingStart),
            "RELATIONSHIP_ADD" => parse!(RelationshipAdd),
            "RELATIONSHIP_REMOVE" => parse!(RelationshipRemove),
            "PRESENCE_UPDATE" => parse!(PresenceUpdate),
            "GUILD_MEMBER_ADD" => parse!(GuildMemberAdd),
            "GUILD_MEMBER_REMOVE" => parse!(GuildMemberRemove),
            "GUILD_MEMBER_UPDATE" => parse!(GuildMemberUpdate),
            "MESSAGE_REACTION_ADD" => parse!(MessageReactionAdd),
            "MESSAGE_REACTION_ADD_MANY" => parse!(MessageReactionAddMany),
            "MESSAGE_REACTION_REMOVE" => parse!(MessageReactionRemove),
            "MESSAGE_REACTION_REMOVE_ALL" => parse!(MessageReactionRemoveAll),
            "MESSAGE_REACTION_REMOVE_EMOJI" => parse!(MessageReactionRemoveEmoji),
            "VOICE_STATE_UPDATE" => parse!(VoiceStateUpdate),
            "CHANNEL_CREATE" => parse!(ChannelCreate),
            "CHANNEL_UPDATE" => parse!(ChannelUpdate),
            "CHANNEL_DELETE" => parse!(ChannelDelete),
            "CHANNEL_PINS_UPDATE" => parse!(ChannelPinsUpdate),
            "GUILD_CREATE" => parse!(GuildCreate),
            "GUILD_UPDATE" => parse!(GuildUpdate),
            "GUILD_DELETE" => parse!(GuildDelete),
            "GUILD_ROLE_CREATE" => parse!(GuildRoleCreate),
            "GUILD_ROLE_UPDATE" => parse!(GuildRoleUpdate),
            "GUILD_ROLE_DELETE" => parse!(GuildRoleDelete),
            "GUILD_BAN_ADD" => parse!(GuildBanAdd),
            "GUILD_BAN_REMOVE" => parse!(GuildBanRemove),
            "USER_UPDATE" => parse!(UserUpdate),
            "INTERACTION_CREATE" => serde_json::from_value(data.clone())
                .map(|e| TypedEvent::InteractionCreate(Box::new(e)))
                .unwrap_or_else(|e| unparsed(event_type, data, e)),
            "INTERACTION_SUCCESS" => parse!(InteractionSuccess),
            "INTERACTION_FAILURE" => parse!(InteractionFailure),
            "THREAD_CREATE" => parse!(ThreadCreate),
            "THREAD_UPDATE" => parse!(ThreadUpdate),
            "THREAD_DELETE" => parse!(ThreadDelete),
            "THREAD_LIST_SYNC" => parse!(ThreadListSync),
            "THREAD_MEMBER_UPDATE" => parse!(ThreadMemberUpdate),
            "VOICE_SERVER_UPDATE" => parse!(VoiceServerUpdate),
            "WEBHOOKS_UPDATE" => parse!(WebhookUpdate),
            "GUILD_AUDIT_LOG_ENTRY_CREATE" => parse!(GuildAuditLogEntryCreate),
            "AUTO_MODERATION_RULE_CREATE" => parse!(AutoModerationRuleCreate),
            "AUTO_MODERATION_RULE_UPDATE" => parse!(AutoModerationRuleUpdate),
            "AUTO_MODERATION_RULE_DELETE" => parse!(AutoModerationRuleDelete),
            "AUTO_MODERATION_ACTION_EXECUTION" => parse!(AutoModerationActionExecution),
            "STAGE_INSTANCE_CREATE" => parse!(StageInstanceCreate),
            "STAGE_INSTANCE_UPDATE" => parse!(StageInstanceUpdate),
            "STAGE_INSTANCE_DELETE" => parse!(StageInstanceDelete),
            "GUILD_SCHEDULED_EVENT_CREATE" => parse!(GuildScheduledEventCreate),
            "GUILD_SCHEDULED_EVENT_UPDATE" => parse!(GuildScheduledEventUpdate),
            "GUILD_SCHEDULED_EVENT_DELETE" => parse!(GuildScheduledEventDelete),
            "GUILD_SCHEDULED_EVENT_USER_ADD" => parse!(GuildScheduledEventUserAdd),
            "GUILD_SCHEDULED_EVENT_USER_REMOVE" => parse!(GuildScheduledEventUserRemove),
            "SOUNDBOARD_SOUND_CREATE" => parse!(SoundboardSoundCreate),
            "SOUNDBOARD_SOUND_UPDATE" => parse!(SoundboardSoundUpdate),
            "SOUNDBOARD_SOUND_DELETE" => parse!(SoundboardSoundDelete),
            "GUILD_MEMBERS_CHUNK" => serde_json::from_value(data.clone())
                .map(|e| TypedEvent::GuildMembersChunk(Box::new(e)))
                .unwrap_or_else(|e| unparsed(event_type, data, e)),
            "MESSAGE_POLL_VOTE_ADD" => parse!(MessagePollVoteAdd),
            "MESSAGE_POLL_VOTE_REMOVE" => parse!(MessagePollVoteRemove),
            "ENTITLEMENT_CREATE" => parse!(EntitlementCreate),
            "ENTITLEMENT_UPDATE" => parse!(EntitlementUpdate),
            "ENTITLEMENT_DELETE" => parse!(EntitlementDelete),
            "INTEGRATION_CREATE" => parse!(IntegrationCreate),
            "INTEGRATION_UPDATE" => parse!(IntegrationUpdate),
            "INTEGRATION_DELETE" => parse!(IntegrationDelete),
            "GUILD_SOUNDBOARD_SOUND_CREATE" => parse!(GuildSoundboardSoundCreate),
            "GUILD_SOUNDBOARD_SOUND_UPDATE" => parse!(GuildSoundboardSoundUpdate),
            "GUILD_SOUNDBOARD_SOUND_DELETE" => parse!(GuildSoundboardSoundDelete),
            "GUILD_SOUNDBOARD_SOUNDS_UPDATE" => parse!(GuildSoundboardSoundsUpdate),
            "SOUNDBOARD_SOUNDS" => parse!(SoundboardSounds),
            "THREAD_MEMBERS_UPDATE" => parse!(ThreadMembersUpdate),
            "GUILD_MEMBER_LIST_UPDATE" => parse!(GuildMemberListUpdate),
            "THREAD_MEMBER_LIST_UPDATE" => parse!(ThreadMemberListUpdate),
            "INVITE_CREATE" => parse!(InviteCreate),
            "INVITE_DELETE" => parse!(InviteDelete),
            "APPLICATION_COMMAND_PERMISSIONS_UPDATE" => parse!(ApplicationCommandPermissionsUpdate),
            "VOICE_CHANNEL_EFFECT_SEND" => parse!(VoiceChannelEffectSend),
            "GUILD_EMOJIS_UPDATE" => parse!(GuildEmojisUpdate),
            "GUILD_STICKERS_UPDATE" => parse!(GuildStickersUpdate),
            "GUILD_INTEGRATIONS_UPDATE" => parse!(GuildIntegrationsUpdate),
            "CHANNEL_INFO" => parse!(ChannelInfo),
            "VOICE_CHANNEL_STATUS_UPDATE" => parse!(VoiceChannelStatusUpdate),
            "VOICE_CHANNEL_START_TIME_UPDATE" => parse!(VoiceChannelStartTimeUpdate),
            "SESSIONS_REPLACE" => parse!(SessionsReplace),
            "CONTENT_INVENTORY_INBOX_STALE" => parse!(ContentInventoryInboxStale),
            "READY_SUPPLEMENTAL" => serde_json::from_value(data.clone())
                .map(|e| TypedEvent::ReadySupplemental(Box::new(e)))
                .unwrap_or_else(|e| unparsed(event_type, data, e)),
            "USER_SETTINGS_PROTO_UPDATE" => parse!(UserSettingsProtoUpdate),
            "USER_GUILD_SETTINGS_UPDATE" => TypedEvent::UserGuildSettingsUpdate(data),
            "CONVERSATION_SUMMARY_UPDATE" => parse!(ConversationSummaryUpdate),
            "EMBEDDED_ACTIVITY_UPDATE_V2" => parse!(EmbeddedActivityUpdateV2),
            "CALL_CREATE" => parse!(CallCreate),
            "CALL_UPDATE" => parse!(CallUpdate),
            "CALL_DELETE" => parse!(CallDelete),
            "MESSAGE_ACK" => parse!(MessageAck),
            "CHANNEL_RECIPIENT_ADD" => parse!(ChannelRecipientAdd),
            "CHANNEL_RECIPIENT_REMOVE" => parse!(ChannelRecipientRemove),
            "NOTIFICATION_CENTER_ITEM_CREATE" => serde_json::from_value(data.clone())
                .map(|e| TypedEvent::NotificationCenterItemCreate(Box::new(e)))
                .unwrap_or_else(|e| unparsed(event_type, data, e)),
            "REACTION_NOTIFICATION_SENT" => parse!(ReactionNotificationSent),
            "GENERIC_PUSH_NOTIFICATION_SENT" => parse!(GenericPushNotificationSent),
            "RELATIONSHIP_UPDATE" => parse!(RelationshipUpdate),
            "USER_APPLICATION_IDENTITY_UPDATE" => parse!(UserApplicationIdentityUpdate),
            "USER_REQUIRED_ACTION_UPDATE" => parse!(UserRequiredActionUpdate),
            "DM_SETTINGS_UPSELL_SHOW" => parse!(DmSettingsUpsellShow),
            "GUILD_APPLICATION_COMMAND_INDEX_UPDATE" => parse!(GuildApplicationCommandIndexUpdate),
            "GUILD_APPLIED_BOOSTS_UPDATE" => parse!(GuildAppliedBoostsUpdate),
            "SUBSCRIPTION_CREATE" => parse!(SubscriptionCreate),
            "SUBSCRIPTION_UPDATE" => parse!(SubscriptionUpdate),
            "SUBSCRIPTION_DELETE" => parse!(SubscriptionDelete),
            _ => TypedEvent::Unknown {
                event_type: event_type.to_string(),
                data,
            },
        }
    }

    /// Get the event type name
    pub fn event_type(&self) -> &str {
        match self {
            TypedEvent::Ready(_) => "READY",
            TypedEvent::Resumed(_) => "RESUMED",
            TypedEvent::MessageCreate(_) => "MESSAGE_CREATE",
            TypedEvent::MessageUpdate(_) => "MESSAGE_UPDATE",
            TypedEvent::MessageDelete(_) => "MESSAGE_DELETE",
            TypedEvent::MessageDeleteBulk(_) => "MESSAGE_DELETE_BULK",
            TypedEvent::TypingStart(_) => "TYPING_START",
            TypedEvent::RelationshipAdd(_) => "RELATIONSHIP_ADD",
            TypedEvent::RelationshipRemove(_) => "RELATIONSHIP_REMOVE",
            TypedEvent::PresenceUpdate(_) => "PRESENCE_UPDATE",
            TypedEvent::GuildMemberAdd(_) => "GUILD_MEMBER_ADD",
            TypedEvent::GuildMemberRemove(_) => "GUILD_MEMBER_REMOVE",
            TypedEvent::GuildMemberUpdate(_) => "GUILD_MEMBER_UPDATE",
            TypedEvent::MessageReactionAdd(_) => "MESSAGE_REACTION_ADD",
            TypedEvent::MessageReactionAddMany(_) => "MESSAGE_REACTION_ADD_MANY",
            TypedEvent::MessageReactionRemove(_) => "MESSAGE_REACTION_REMOVE",
            TypedEvent::MessageReactionRemoveAll(_) => "MESSAGE_REACTION_REMOVE_ALL",
            TypedEvent::MessageReactionRemoveEmoji(_) => "MESSAGE_REACTION_REMOVE_EMOJI",
            TypedEvent::VoiceStateUpdate(_) => "VOICE_STATE_UPDATE",
            TypedEvent::ChannelCreate(_) => "CHANNEL_CREATE",
            TypedEvent::ChannelUpdate(_) => "CHANNEL_UPDATE",
            TypedEvent::ChannelDelete(_) => "CHANNEL_DELETE",
            TypedEvent::ChannelPinsUpdate(_) => "CHANNEL_PINS_UPDATE",
            TypedEvent::GuildCreate(_) => "GUILD_CREATE",
            TypedEvent::GuildUpdate(_) => "GUILD_UPDATE",
            TypedEvent::GuildDelete(_) => "GUILD_DELETE",
            TypedEvent::GuildRoleCreate(_) => "GUILD_ROLE_CREATE",
            TypedEvent::GuildRoleUpdate(_) => "GUILD_ROLE_UPDATE",
            TypedEvent::GuildRoleDelete(_) => "GUILD_ROLE_DELETE",
            TypedEvent::GuildBanAdd(_) => "GUILD_BAN_ADD",
            TypedEvent::GuildBanRemove(_) => "GUILD_BAN_REMOVE",
            TypedEvent::UserUpdate(_) => "USER_UPDATE",
            TypedEvent::InteractionCreate(_) => "INTERACTION_CREATE",
            TypedEvent::InteractionSuccess(_) => "INTERACTION_SUCCESS",
            TypedEvent::InteractionFailure(_) => "INTERACTION_FAILURE",
            TypedEvent::ThreadCreate(_) => "THREAD_CREATE",
            TypedEvent::ThreadUpdate(_) => "THREAD_UPDATE",
            TypedEvent::ThreadDelete(_) => "THREAD_DELETE",
            TypedEvent::ThreadListSync(_) => "THREAD_LIST_SYNC",
            TypedEvent::ThreadMemberUpdate(_) => "THREAD_MEMBER_UPDATE",
            TypedEvent::VoiceServerUpdate(_) => "VOICE_SERVER_UPDATE",
            TypedEvent::WebhookUpdate(_) => "WEBHOOKS_UPDATE",
            TypedEvent::GuildAuditLogEntryCreate(_) => "GUILD_AUDIT_LOG_ENTRY_CREATE",
            TypedEvent::AutoModerationRuleCreate(_) => "AUTO_MODERATION_RULE_CREATE",
            TypedEvent::AutoModerationRuleUpdate(_) => "AUTO_MODERATION_RULE_UPDATE",
            TypedEvent::AutoModerationRuleDelete(_) => "AUTO_MODERATION_RULE_DELETE",
            TypedEvent::AutoModerationActionExecution(_) => "AUTO_MODERATION_ACTION_EXECUTION",
            TypedEvent::StageInstanceCreate(_) => "STAGE_INSTANCE_CREATE",
            TypedEvent::StageInstanceUpdate(_) => "STAGE_INSTANCE_UPDATE",
            TypedEvent::StageInstanceDelete(_) => "STAGE_INSTANCE_DELETE",
            TypedEvent::GuildScheduledEventCreate(_) => "GUILD_SCHEDULED_EVENT_CREATE",
            TypedEvent::GuildScheduledEventUpdate(_) => "GUILD_SCHEDULED_EVENT_UPDATE",
            TypedEvent::GuildScheduledEventDelete(_) => "GUILD_SCHEDULED_EVENT_DELETE",
            TypedEvent::GuildScheduledEventUserAdd(_) => "GUILD_SCHEDULED_EVENT_USER_ADD",
            TypedEvent::GuildScheduledEventUserRemove(_) => "GUILD_SCHEDULED_EVENT_USER_REMOVE",
            TypedEvent::SoundboardSoundCreate(_) => "SOUNDBOARD_SOUND_CREATE",
            TypedEvent::SoundboardSoundUpdate(_) => "SOUNDBOARD_SOUND_UPDATE",
            TypedEvent::SoundboardSoundDelete(_) => "SOUNDBOARD_SOUND_DELETE",
            TypedEvent::GuildMembersChunk(_) => "GUILD_MEMBERS_CHUNK",
            TypedEvent::MessagePollVoteAdd(_) => "MESSAGE_POLL_VOTE_ADD",
            TypedEvent::MessagePollVoteRemove(_) => "MESSAGE_POLL_VOTE_REMOVE",
            TypedEvent::EntitlementCreate(_) => "ENTITLEMENT_CREATE",
            TypedEvent::EntitlementUpdate(_) => "ENTITLEMENT_UPDATE",
            TypedEvent::EntitlementDelete(_) => "ENTITLEMENT_DELETE",
            TypedEvent::IntegrationCreate(_) => "INTEGRATION_CREATE",
            TypedEvent::IntegrationUpdate(_) => "INTEGRATION_UPDATE",
            TypedEvent::IntegrationDelete(_) => "INTEGRATION_DELETE",
            TypedEvent::GuildSoundboardSoundCreate(_) => "GUILD_SOUNDBOARD_SOUND_CREATE",
            TypedEvent::GuildSoundboardSoundUpdate(_) => "GUILD_SOUNDBOARD_SOUND_UPDATE",
            TypedEvent::GuildSoundboardSoundDelete(_) => "GUILD_SOUNDBOARD_SOUND_DELETE",
            TypedEvent::GuildSoundboardSoundsUpdate(_) => "GUILD_SOUNDBOARD_SOUNDS_UPDATE",
            TypedEvent::SoundboardSounds(_) => "SOUNDBOARD_SOUNDS",
            TypedEvent::ThreadMembersUpdate(_) => "THREAD_MEMBERS_UPDATE",
            TypedEvent::GuildMemberListUpdate(_) => "GUILD_MEMBER_LIST_UPDATE",
            TypedEvent::ThreadMemberListUpdate(_) => "THREAD_MEMBER_LIST_UPDATE",
            TypedEvent::InviteCreate(_) => "INVITE_CREATE",
            TypedEvent::InviteDelete(_) => "INVITE_DELETE",
            TypedEvent::ApplicationCommandPermissionsUpdate(_) => {
                "APPLICATION_COMMAND_PERMISSIONS_UPDATE"
            }
            TypedEvent::VoiceChannelEffectSend(_) => "VOICE_CHANNEL_EFFECT_SEND",
            TypedEvent::GuildEmojisUpdate(_) => "GUILD_EMOJIS_UPDATE",
            TypedEvent::GuildStickersUpdate(_) => "GUILD_STICKERS_UPDATE",
            TypedEvent::GuildIntegrationsUpdate(_) => "GUILD_INTEGRATIONS_UPDATE",
            TypedEvent::SubscriptionCreate(_) => "SUBSCRIPTION_CREATE",
            TypedEvent::SubscriptionUpdate(_) => "SUBSCRIPTION_UPDATE",
            TypedEvent::SubscriptionDelete(_) => "SUBSCRIPTION_DELETE",
            TypedEvent::ChannelInfo(_) => "CHANNEL_INFO",
            TypedEvent::VoiceChannelStatusUpdate(_) => "VOICE_CHANNEL_STATUS_UPDATE",
            TypedEvent::VoiceChannelStartTimeUpdate(_) => "VOICE_CHANNEL_START_TIME_UPDATE",
            TypedEvent::SessionsReplace(_) => "SESSIONS_REPLACE",
            TypedEvent::ContentInventoryInboxStale(_) => "CONTENT_INVENTORY_INBOX_STALE",
            TypedEvent::ReadySupplemental(_) => "READY_SUPPLEMENTAL",
            TypedEvent::UserSettingsProtoUpdate(_) => "USER_SETTINGS_PROTO_UPDATE",
            TypedEvent::UserGuildSettingsUpdate(_) => "USER_GUILD_SETTINGS_UPDATE",
            TypedEvent::ConversationSummaryUpdate(_) => "CONVERSATION_SUMMARY_UPDATE",
            TypedEvent::EmbeddedActivityUpdateV2(_) => "EMBEDDED_ACTIVITY_UPDATE_V2",
            TypedEvent::CallCreate(_) => "CALL_CREATE",
            TypedEvent::CallUpdate(_) => "CALL_UPDATE",
            TypedEvent::CallDelete(_) => "CALL_DELETE",
            TypedEvent::MessageAck(_) => "MESSAGE_ACK",
            TypedEvent::ChannelRecipientAdd(_) => "CHANNEL_RECIPIENT_ADD",
            TypedEvent::ChannelRecipientRemove(_) => "CHANNEL_RECIPIENT_REMOVE",
            TypedEvent::NotificationCenterItemCreate(_) => "NOTIFICATION_CENTER_ITEM_CREATE",
            TypedEvent::ReactionNotificationSent(_) => "REACTION_NOTIFICATION_SENT",
            TypedEvent::GenericPushNotificationSent(_) => "GENERIC_PUSH_NOTIFICATION_SENT",
            TypedEvent::RelationshipUpdate(_) => "RELATIONSHIP_UPDATE",
            TypedEvent::UserApplicationIdentityUpdate(_) => "USER_APPLICATION_IDENTITY_UPDATE",
            TypedEvent::UserRequiredActionUpdate(_) => "USER_REQUIRED_ACTION_UPDATE",
            TypedEvent::DmSettingsUpsellShow(_) => "DM_SETTINGS_UPSELL_SHOW",
            TypedEvent::GuildApplicationCommandIndexUpdate(_) => {
                "GUILD_APPLICATION_COMMAND_INDEX_UPDATE"
            }
            TypedEvent::GuildAppliedBoostsUpdate(_) => "GUILD_APPLIED_BOOSTS_UPDATE",
            TypedEvent::Unknown { event_type, .. } => event_type,
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;
    use crate::types::MessageType;

    #[test]
    fn from_raw_parses_a_known_event() {
        let event = TypedEvent::from_raw("MESSAGE_DELETE", json!({ "id": "1", "channel_id": "2" }));
        assert!(matches!(event, TypedEvent::MessageDelete(e) if e.id == "1"));
    }

    #[test]
    fn from_raw_keeps_the_payload_of_an_event_that_does_not_parse() {
        let data = json!({ "id": 5 });
        let event = TypedEvent::from_raw("MESSAGE_DELETE", data.clone());
        assert!(
            matches!(&event, TypedEvent::Unknown { event_type, data: d }
                if event_type == "MESSAGE_DELETE" && *d == data),
            "got {event:?}"
        );
    }

    /// Parses `data` as `event_type`, failing the test when it falls back to
    /// [`TypedEvent::Unknown`] or comes back as another event.
    fn parse(event_type: &str, data: Value) -> TypedEvent {
        let event = TypedEvent::from_raw(event_type, data);
        assert!(
            !matches!(event, TypedEvent::Unknown { .. }) && event.event_type() == event_type,
            "the {event_type} fixture must parse into its own variant, got {event:?}"
        );
        event
    }

    #[test]
    fn user_ready_in_its_normalized_form_parses() {
        // As `normalize_dispatch` leaves it: the deduplicated relationship got
        // its `user` back from `users`, and the guild's `properties` were lifted.
        let event = parse(
            "READY",
            json!({
                "v": 9,
                "user": { "id": "7", "username": "me" },
                "session_id": "s",
                "users": [{ "id": "8", "username": "friend" }],
                "relationships": [{
                    "id": "8", "type": 1, "user_id": "8",
                    "user": { "id": "8", "username": "friend" }
                }],
                "guilds": [{
                    "id": "g1", "name": "Guild", "data_mode": "full",
                    "properties": { "id": "g1", "name": "Guild" },
                    "channels": [{ "id": "c1", "type": 0, "guild_id": "g1" }]
                }]
            }),
        );
        let TypedEvent::Ready(ready) = event else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(ready.session_id, "s");
        assert_eq!(
            ready.relationships[0]
                .user
                .as_ref()
                .map(|u| u.username.as_str()),
            Some("friend")
        );
        assert_eq!(ready.guilds.len(), 1);
    }

    #[test]
    fn user_guild_create_in_its_normalized_form_parses() {
        let event = parse(
            "GUILD_CREATE",
            json!({
                "id": "g1", "name": "Guild", "owner_id": "7", "data_mode": "full",
                "properties": { "id": "g1", "name": "Guild", "owner_id": "7" },
                "channels": [
                    { "id": "c1", "type": 0, "guild_id": "g1" },
                    { "id": "c2", "type": 99, "guild_id": "g1" }
                ],
                "roles": [{ "id": "g1", "name": "@everyone", "permissions": "1024" }]
            }),
        );
        let TypedEvent::GuildCreate(created) = event else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(created.guild.name.as_deref(), Some("Guild"));
        assert_eq!(
            created.guild.channels.len(),
            2,
            "an unknown channel type is kept"
        );
        assert_eq!(created.guild.channels[0].guild_id.as_deref(), Some("g1"));
    }

    #[test]
    fn message_update_carries_stickers_polls_and_snapshots() {
        let event = parse(
            "MESSAGE_UPDATE",
            json!({
                "id": "1", "channel_id": "9", "content": "fwd",
                "edited_timestamp": "2026-01-01T00:00:01+00:00",
                "message_snapshots": [{ "message": {
                    "type": 0, "content": "original", "timestamp": "2026-01-01T00:00:00+00:00"
                }}],
                "sticker_items": [{ "id": "4", "name": "wave", "format_type": 1 }],
                "poll": { "question": { "text": "lunch?" }, "answers": [] }
            }),
        );
        let TypedEvent::MessageUpdate(update) = event else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(
            update.sticker_items.as_ref().map(|s| s[0].name.as_str()),
            Some("wave")
        );
        assert_eq!(
            update
                .poll
                .as_ref()
                .and_then(|p| p.question.text.as_deref()),
            Some("lunch?")
        );
        assert_eq!(
            update
                .message_snapshots
                .as_ref()
                .and_then(|s| s[0].message.content.as_deref()),
            Some("original")
        );
    }

    #[test]
    fn ready_carries_presences_guild_settings_and_either_read_state_shape() {
        let ready = |read_state: Value| {
            let event = parse(
                "READY",
                json!({
                    "v": 9, "user": { "id": "7", "username": "me" }, "session_id": "s",
                    "presences": [{
                        "user": { "id": "8", "username": "friend" }, "status": "idle",
                        "client_status": { "desktop": "idle" }, "processed_at_timestamp": 0,
                        "hidden_activities": [], "restricted_application": null,
                        "activities": [{ "type": 4, "name": "Custom Status", "state": "away" }]
                    }],
                    "user_guild_settings": { "version": 3, "partial": false, "entries": [] },
                    "read_state": read_state
                }),
            );
            let TypedEvent::Ready(ready) = event else {
                unreachable!("parse checked the variant")
            };
            ready
        };
        let entries = json!([
            { "id": "20", "last_message_id": "21", "mention_count": 2 },
            { "id": "1", "read_state_type": 1 }
        ]);

        let versioned = ready(json!({ "version": 5, "partial": false, "entries": entries }));
        assert_eq!(versioned.presences[0].user.id, "8");
        assert_eq!(
            versioned.presences[0].activities[0].state.as_deref(),
            Some("away")
        );
        assert!(versioned.presences[0].guild_id.is_none());
        assert_eq!(
            versioned
                .user_guild_settings
                .as_ref()
                .map(|s| &s["version"]),
            Some(&json!(3))
        );
        let read_state = versioned.read_state.expect("a versioned read_state parses");
        assert_eq!((read_state.version, read_state.partial), (Some(5), false));
        let channel = &read_state.entries[0];
        assert_eq!(
            (
                channel.last_message_id.as_deref(),
                channel.mention_count,
                channel.read_state_type
            ),
            (Some("21"), 2, 0)
        );
        assert_eq!(read_state.entries[1].read_state_type, 1);

        let plain = ready(entries)
            .read_state
            .expect("a plain read_state array parses");
        assert_eq!((plain.version, plain.entries.len()), (None, 2));
        assert!(
            ready(json!({ "entries": "unexpected" }))
                .read_state
                .is_none(),
            "a read_state that does not parse is left out, and READY still parses"
        );

        let event = parse(
            "USER_GUILD_SETTINGS_UPDATE",
            json!({ "guild_id": "1", "muted": true }),
        );
        assert!(matches!(event, TypedEvent::UserGuildSettingsUpdate(v) if v["muted"] == true));
    }

    #[test]
    fn ready_leaves_out_only_the_presences_and_read_states_that_do_not_parse() {
        let event = parse(
            "READY",
            json!({
                "v": 9, "user": { "id": "7", "username": "me" }, "session_id": "s",
                "presences": [
                    { "user_id": "8", "status": "online" },
                    { "user": { "id": "9" }, "status": "dnd" }
                ],
                "read_state": { "version": 1, "partial": false, "entries": [
                    { "id": "20", "last_message_id": 0, "mention_count": 1 },
                    { "id": "21", "last_message_id": 22 },
                    { "last_message_id": "23" }
                ] }
            }),
        );
        let TypedEvent::Ready(ready) = event else {
            unreachable!("parse checked the variant")
        };
        let presences: Vec<&str> = ready.presences.iter().map(|p| p.user.id.as_str()).collect();
        assert_eq!(presences, ["9"], "the deduped `user_id` shape is left out");
        let entries: Vec<(&str, Option<&str>, u32)> = ready
            .read_state
            .as_ref()
            .expect("one bad entry does not cost the read state")
            .entries
            .iter()
            .map(|e| (e.id.as_str(), e.last_message_id.as_deref(), e.mention_count))
            .collect();
        assert_eq!(entries, [("20", None, 1), ("21", Some("22"), 0)]);
    }

    #[test]
    fn message_update_carries_the_whole_message_and_a_partial_still_parses() {
        let event = parse(
            "MESSAGE_UPDATE",
            json!({
                "id": "1", "channel_id": "9", "channel_type": 11, "guild_id": "2",
                "type": 18, "flags": 32, "content": "topic", "tts": false, "pinned": false,
                "timestamp": "2026-01-01T00:00:00+00:00",
                "edited_timestamp": null, "mention_everyone": false, "mentions": [],
                "mention_roles": [], "attachments": [], "embeds": [], "components": [],
                "author": { "id": "7", "username": "a" },
                "message_reference": { "type": 0, "channel_id": "30", "guild_id": "2" }
            }),
        );
        let TypedEvent::MessageUpdate(update) = event else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(update.content.as_deref(), Some("topic"));
        let message = update.message.expect("a whole message is kept whole");
        assert_eq!(message.message_type, MessageType::ThreadCreated);
        assert_eq!(message.thread_id(), Some("30"));

        let unfurl = parse(
            "MESSAGE_UPDATE",
            json!({ "id": "1", "channel_id": "9", "guild_id": "2", "embeds": [{ "type": "link" }] }),
        );
        let TypedEvent::MessageUpdate(unfurl) = unfurl else {
            unreachable!("parse checked the variant")
        };
        assert!(
            unfurl.message.is_none(),
            "an embed-only update is no whole message"
        );
        assert_eq!(unfurl.embeds.len(), 1);
    }

    #[test]
    fn a_whole_message_update_fills_the_fields_the_field_parse_would() {
        let payload = json!({
            "id": "1", "channel_id": "9", "guild_id": "2", "type": 0, "content": "v2",
            "timestamp": "2026-01-01T00:00:00+00:00",
            "edited_timestamp": "2026-01-01T00:00:01+00:00",
            "author": { "id": "7", "username": "a" },
            "embeds": [{ "type": "rich", "title": "t" }],
            "attachments": [{ "id": "3", "filename": "f.png", "size": 1, "url": "u", "proxy_url": "p" }],
            "sticker_items": [{ "id": "4", "name": "wave", "format_type": 1 }],
            "poll": { "question": { "text": "q" }, "answers": [] }
        });
        let shared = <MessageUpdateEvent as Deserialize>::deserialize(&payload)
            .expect("a whole message parses");
        assert!(shared.message.is_some(), "the payload is a whole message");
        let fields = MessageUpdateEvent::deserialize(&payload).expect("the fields parse");
        let shared = MessageUpdateEvent {
            message: None,
            ..shared
        };
        assert_eq!(format!("{shared:?}"), format!("{fields:?}"));
    }

    #[test]
    fn a_push_notification_with_string_scalars_parses() {
        // The key set of a recorded GENERIC_PUSH_NOTIFICATION_SENT, with
        // made-up values: every scalar is a string, and the message type is
        // under `message_type_`.
        let mut data = json!({
            "type": "message", "tracking_type": "t", "notification_type": "n",
            "title": "title", "body": "body", "subtitle": "sub", "route": "r",
            "deeplink": "https://example.invalid/x", "icon": "https://example.invalid/i",
            "channel_id": "10", "channel_type": "1", "guild_id": null, "message_id": "11",
            "message_type_": "0", "notif_type_id": "23", "notif_instance_id": "i",
            "expand_subtitle": "true", "scheduled_at": "2026-01-01T00:00:00Z",
            "user_id": "12", "user_username": "someone", "user_discriminator": null,
            "user_avatar": "a"
        });
        let read = |data: &Value| {
            let TypedEvent::GenericPushNotificationSent(push) =
                parse("GENERIC_PUSH_NOTIFICATION_SENT", data.clone())
            else {
                unreachable!("parse checked the variant")
            };
            (push.channel_type, push.message_type)
        };
        assert_eq!(read(&data), (Some(1), Some(0)));
        data["channel_type"] = json!(3);
        data["message_type"] = json!(19);
        data.as_object_mut()
            .expect("the fixture is an object")
            .remove("message_type_");
        assert_eq!(read(&data), (Some(3), Some(19)), "integers are read too");
    }

    #[test]
    fn reaction_add_and_its_debounced_batch_parse() {
        let single = parse(
            "MESSAGE_REACTION_ADD",
            json!({
                "user_id": "7", "channel_id": "9", "message_id": "1", "guild_id": "g1",
                "emoji": { "id": null, "name": "👍" }, "burst": false, "type": 0
            }),
        );
        assert!(matches!(single, TypedEvent::MessageReactionAdd(e) if e.user_id == "7"));

        let batch = parse(
            "MESSAGE_REACTION_ADD_MANY",
            json!({
                "channel_id": "9", "message_id": "1", "guild_id": "g1",
                "reactions": [
                    { "users": ["7", "8"], "emoji": { "id": null, "name": "👍" } },
                    { "users": ["9"], "emoji": { "id": "5", "name": "party", "animated": true } }
                ]
            }),
        );
        let TypedEvent::MessageReactionAddMany(batch) = batch else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(batch.message_id, "1");
        assert_eq!(batch.reactions[0].users, ["7", "8"]);
        assert_eq!(batch.reactions[1].emoji.id.as_deref(), Some("5"));
    }

    #[test]
    fn interaction_success_and_failure_parse() {
        let success = parse("INTERACTION_SUCCESS", json!({ "id": "1", "nonce": "42" }));
        assert!(
            matches!(&success, TypedEvent::InteractionSuccess(e)
                if e.id == "1" && e.nonce.as_deref() == Some("42")),
            "got {success:?}"
        );
        let failure = parse(
            "INTERACTION_FAILURE",
            json!({ "id": "1", "nonce": "42", "reason_code": 2 }),
        );
        assert!(
            matches!(&failure, TypedEvent::InteractionFailure(e) if e.reason_code == Some(2)),
            "got {failure:?}"
        );
    }

    #[test]
    fn interaction_create_parses_for_a_user_session_and_a_bot() {
        let user = parse("INTERACTION_CREATE", json!({ "id": "1", "nonce": "42" }));
        assert!(
            matches!(&user, TypedEvent::InteractionCreate(i)
                if i.nonce.as_deref() == Some("42") && i.application_id.is_empty()),
            "got {user:?}"
        );

        let bot = parse(
            "INTERACTION_CREATE",
            json!({
                "id": "1", "application_id": "2", "type": 3, "token": "t", "version": 1,
                "channel_id": "9",
                "data": { "custom_id": "ok", "component_type": 2 }
            }),
        );
        assert!(
            matches!(&bot, TypedEvent::InteractionCreate(i)
                if i.application_id == "2" && i.interaction_type == 3 && i.nonce.is_none()),
            "got {bot:?}"
        );
    }

    #[test]
    fn voice_channel_effect_sound_id_may_be_an_integer() {
        let effect = |sound_id: Value| {
            let event = parse(
                "VOICE_CHANNEL_EFFECT_SEND",
                json!({
                    "channel_id": "9", "guild_id": "g1", "user_id": "7",
                    "animation_type": null, "animation_id": 0, "emoji": null,
                    "sound_id": sound_id, "sound_volume": 0.5
                }),
            );
            let TypedEvent::VoiceChannelEffectSend(effect) = event else {
                unreachable!("parse checked the variant")
            };
            effect.sound_id
        };
        assert_eq!(effect(json!(3)).as_deref(), Some("3"), "a default sound");
        assert_eq!(effect(json!("1234")).as_deref(), Some("1234"));
        assert_eq!(effect(Value::Null), None);
    }

    #[test]
    fn embedded_activity_update_v2_is_the_activity_instance() {
        let event = parse(
            "EMBEDDED_ACTIVITY_UPDATE_V2",
            json!({
                "application_id": "2", "instance_id": "3", "launch_id": "4",
                "composite_instance_id": "2:3",
                "location": { "id": "pc:9", "kind": "pc", "channel_id": "9" },
                "participants": [{ "user_id": "7", "session_id": "s", "nonce": null }]
            }),
        );
        let TypedEvent::EmbeddedActivityUpdateV2(activity) = event else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(activity.location.channel_id, "9");
        assert_eq!(
            activity.location.guild_id, None,
            "a DM activity has no guild"
        );
        assert_eq!(activity.participants[0].user_id, "7");
    }

    #[test]
    fn member_list_pages_parse_and_keep_what_they_do_not_model() {
        let presence = json!({
            "user": { "id": "7" }, "status": "idle", "processed_at_timestamp": 0,
            "client_status": { "web": "idle" }, "activities": [], "game": null
        });
        let member = json!({
            "user": { "id": "7", "username": "member7" }, "roles": ["3"], "nick": null,
            "joined_at": "2026-01-01T00:00:00+00:00", "deaf": false, "mute": false,
            "pending": false, "flags": 0, "presence": presence
        });
        let event = parse(
            "GUILD_MEMBER_LIST_UPDATE",
            json!({
                "guild_id": "1", "id": "everyone", "member_count": 2, "online_count": 1,
                "groups": [{ "id": "online", "count": 1 }, { "id": "offline", "count": 1 }],
                "ops": [
                    { "op": "SYNC", "range": [0, 99], "items": [
                        { "group": { "id": "online", "count": 1 } }, { "member": member }
                    ] },
                    { "op": "DELETE", "index": 1 },
                    { "op": "INSERT", "index": 1, "item": { "member": member } },
                    { "op": "UPDATE", "index": 1, "item": { "divider": {} } },
                    { "op": "INVALIDATE", "range": [0, 99] },
                    { "op": "SHUFFLE", "index": 4 },
                    { "op": "SYNC", "items": [] }
                ]
            }),
        );
        let TypedEvent::GuildMemberListUpdate(page) = event else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(
            page.groups[1],
            MemberListGroup {
                id: "offline".to_string(),
                count: 1
            }
        );
        let ops = &page.ops;
        assert_eq!(ops.len(), 7, "every op is kept: {ops:?}");
        let MemberListOp::Sync {
            range: [0, 99],
            items,
        } = &ops[0]
        else {
            panic!("expected SYNC 0-99, got {:?}", ops[0])
        };
        assert!(matches!(ops[1], MemberListOp::Delete { index: 1 }));
        let MemberListOp::Insert {
            index: 1,
            item: MemberListItem::Member(inserted),
        } = &ops[2]
        else {
            panic!("expected a member INSERT, got {:?}", ops[2])
        };
        let MemberListOp::Update {
            item: MemberListItem::Unknown(divider),
            ..
        } = &ops[3]
        else {
            panic!("expected an UPDATE of an unknown item, got {:?}", ops[3])
        };
        assert!(matches!(
            ops[4],
            MemberListOp::Invalidate { range: [0, 99] }
        ));
        let (MemberListOp::Unknown(shuffle), MemberListOp::Unknown(no_range)) = (&ops[5], &ops[6])
        else {
            panic!("expected two unknown ops, got {:?}", &ops[5..])
        };
        assert!(matches!(&items[0], MemberListItem::Group(g) if g.id == "online"));
        assert_eq!(inserted.member.roles, ["3"]);
        assert_eq!(
            inserted.presence.as_ref().map(|p| p.status.as_str()),
            Some("idle")
        );
        assert_eq!(
            *divider,
            json!({ "divider": {} }),
            "an unknown item is kept"
        );
        assert_eq!(shuffle["op"], "SHUFFLE", "an unknown op is kept");
        assert_eq!(
            no_range["op"], "SYNC",
            "a known op that did not parse is kept"
        );

        let event = parse(
            "THREAD_MEMBER_LIST_UPDATE",
            json!({
                "guild_id": "1", "thread_id": "5",
                "members": [{ "user_id": "7", "member": member, "presence": presence }]
            }),
        );
        let TypedEvent::ThreadMemberListUpdate(thread) = event else {
            unreachable!("parse checked the variant")
        };
        assert_eq!(thread.thread_id, "5");
        assert_eq!(thread.members[0].user_id, "7");
        assert!(thread.members[0].member.is_some() && thread.members[0].presence.is_some());
    }

    #[test]
    fn a_message_of_an_unknown_type_is_still_a_message_create() {
        let event = TypedEvent::from_raw(
            "MESSAGE_CREATE",
            json!({
                "id": "1", "channel_id": "9", "content": "", "type": 250,
                "timestamp": "2026-01-01T00:00:00+00:00",
                "author": { "id": "7", "username": "a" }
            }),
        );
        assert!(
            matches!(&event, TypedEvent::MessageCreate(e)
                if e.message.message_type == MessageType::Unknown(250)),
            "got {event:?}"
        );
    }
}
