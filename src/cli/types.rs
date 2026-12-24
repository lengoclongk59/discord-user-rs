//! Local DTOs for the Discord JSON we consume + the SQLite row type.
//!
//! Insulates the binary from upstream `crate::types` churn — we only
//! deserialize the fields we actually use.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use serde_json::Value;

/// `GET /users/@me` response (fields we use).
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MeResponse {
    pub id: String,
    pub username: String,
    pub global_name: Option<String>,
    #[serde(default)]
    pub mfa_enabled: bool,
    #[serde(default)]
    pub premium_type: u32,
    pub email: Option<String>,
    pub phone: Option<String>,
}

/// `GET /users/@me/guilds` row.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GuildSummary {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub owner: bool,
}

/// `GET /guilds/{id}/channels` row (subset).
#[derive(Debug, Clone, Deserialize, Serialize)]
#[allow(dead_code)] // parent_id is captured for future thread-vs-channel disambiguation
pub struct ChannelDto {
    pub id: String,
    pub name: Option<String>,
    #[serde(rename = "type")]
    pub type_: u32,
    #[serde(default)]
    pub position: i32,
    pub parent_id: Option<String>,
    pub topic: Option<String>,
    /// Set by `GET /channels/{id}` for guild channels and threads.
    #[serde(default)]
    pub guild_id: Option<String>,
    #[serde(default)]
    pub flags: u64,
}

impl ChannelDto {
    /// Whether the channel has a message history the account can read: a
    /// text or announcement channel not marked as hidden from it. Forum and
    /// media channels hold only threads.
    pub fn has_readable_history(&self) -> bool {
        matches!(self.type_, 0 | 5) && !self.is_hidden()
    }

    /// Whether Discord marks the channel as hidden from the account (channel
    /// flag OBFUSCATED): it is listed, but the account cannot view it.
    pub fn is_hidden(&self) -> bool {
        const OBFUSCATED: u64 = 1 << 17;
        self.flags & OBFUSCATED != 0
    }
}

/// `GET /channels/{id}/messages` row (subset). Discord returns messages
/// newest-first; we re-sort ascending by snowflake before insert.
#[derive(Debug, Clone, Deserialize)]
#[allow(dead_code)] // channel_id mirrors API; we use the path param instead
pub struct MessageRaw {
    pub id: String,
    pub channel_id: Option<String>,
    #[serde(default)]
    pub content: String,
    pub timestamp: String,
    #[serde(default)]
    pub edited_timestamp: Option<String>,
    pub author: AuthorDto,
    #[serde(default)]
    pub attachments: Vec<AttachmentDto>,
    #[serde(default)]
    pub embeds: Vec<Value>,
    /// Buttons and selects, and all the text of a Components V2 card, whose
    /// `content` is empty.
    #[serde(default)]
    pub components: Vec<Value>,
    /// A forward carries the forwarded text and files here, not in `content`.
    #[serde(default)]
    pub message_snapshots: Vec<SnapshotDto>,
    #[serde(default)]
    pub sticker_items: Vec<StickerItemDto>,
    #[serde(default)]
    pub poll: Option<PollDto>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SnapshotDto {
    pub message: SnapshotMessageDto,
}

#[derive(Debug, Clone, Deserialize)]
pub struct SnapshotMessageDto {
    #[serde(default)]
    pub content: String,
    #[serde(default)]
    pub attachments: Vec<AttachmentDto>,
    #[serde(default)]
    pub embeds: Vec<Value>,
    #[serde(default)]
    pub components: Vec<Value>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct StickerItemDto {
    pub name: String,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PollDto {
    pub question: PollMediaDto,
}

#[derive(Debug, Clone, Deserialize)]
pub struct PollMediaDto {
    #[serde(default)]
    pub text: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuthorDto {
    pub id: String,
    pub username: String,
    pub global_name: Option<String>,
}

#[derive(Debug, Clone, Deserialize)]
pub struct AttachmentDto {
    pub id: String,
    #[serde(default = "default_filename")]
    pub filename: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub content_type: Option<String>,
    #[serde(default)]
    pub size: u64,
}

fn default_filename() -> String {
    "file".to_string()
}

/// One row of the `attachments` table — keyed by `(msg_id, attach_id)`.
#[derive(Debug, Clone, Serialize)]
pub struct StoredAttachment {
    pub attach_id: String,
    pub filename: String,
    pub url: String,
    pub content_type: Option<String>,
    pub size: u64,
}

/// Caller-provided context used to populate `guild_*` / `channel_name` at
/// write time. Centralises what was previously left as `None` in many call
/// sites.
#[derive(Debug, Clone, Default)]
pub struct ChannelContext {
    pub guild_id: Option<String>,
    pub guild_name: Option<String>,
    pub channel_name: Option<String>,
}

/// SQLite row.
#[derive(Debug, Clone, Serialize)]
pub struct StoredMessage {
    pub msg_id: String,
    pub channel_id: String,
    pub sender_id: Option<String>,
    pub sender_name: String,
    pub content: String,
    pub timestamp: DateTime<Utc>,
    pub guild_id: Option<String>,
    pub guild_name: Option<String>,
    pub channel_name: Option<String>,
    pub edited_timestamp: Option<String>,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub attachments: Vec<StoredAttachment>,
}

impl StoredMessage {
    /// Convert a raw API message into the SQLite row form used by `Db`.
    /// Falls back to `None` for guild/channel name; callers that have
    /// resolved the parent guild should pass a populated `ChannelContext`
    /// via `from_raw_with_ctx`.
    pub fn from_raw(raw: &MessageRaw, channel_id: &str) -> Self {
        Self::from_raw_with_ctx(raw, channel_id, &ChannelContext::default())
    }

    pub fn from_raw_with_ctx(raw: &MessageRaw, channel_id: &str, ctx: &ChannelContext) -> Self {
        let forwarded = raw.message_snapshots.iter().map(|s| {
            let m = &s.message;
            archived_content(
                &m.content,
                m.attachments.iter().map(|a| a.filename.as_str()),
                &m.embeds,
                &m.components,
                [],
            )
        });
        let markers = content_markers(
            forwarded,
            raw.sticker_items.iter().map(|s| s.name.as_str()),
            raw.poll.as_ref().and_then(|p| p.question.text.as_deref()),
        );
        let content = archived_content(
            &raw.content,
            raw.attachments.iter().map(|a| a.filename.as_str()),
            &raw.embeds,
            &raw.components,
            markers,
        );
        // RFC3339 parse is lossy on bad input; fall back to epoch so we
        // don't mint a fake "now" that poisons every chronological query.
        let timestamp = DateTime::parse_from_rfc3339(&raw.timestamp)
            .map(|t| t.with_timezone(&Utc))
            .unwrap_or_else(|_| DateTime::<Utc>::from_timestamp(0, 0).unwrap_or_else(Utc::now));

        let sender_name = raw
            .author
            .global_name
            .clone()
            .filter(|s| !s.is_empty())
            .unwrap_or_else(|| raw.author.username.clone());

        let snapshot_attachments = raw
            .message_snapshots
            .iter()
            .flat_map(|s| &s.message.attachments);
        let attachments = raw
            .attachments
            .iter()
            .chain(snapshot_attachments)
            .filter_map(|a| {
                let url = a.url.clone()?;
                Some(StoredAttachment {
                    attach_id: a.id.clone(),
                    filename: a.filename.clone(),
                    url,
                    content_type: a.content_type.clone(),
                    size: a.size,
                })
            })
            .collect();

        StoredMessage {
            msg_id: raw.id.clone(),
            channel_id: channel_id.to_string(),
            sender_id: Some(raw.author.id.clone()),
            sender_name,
            content,
            timestamp,
            guild_id: ctx.guild_id.clone(),
            guild_name: ctx.guild_name.clone(),
            channel_name: ctx.channel_name.clone(),
            edited_timestamp: raw.edited_timestamp.clone(),
            attachments,
        }
    }
}

/// The archived `content` of a message: its text, then an
/// `[attachment: name]` line per attachment, the text of its embeds and
/// components and the `markers` lines (forwarded text, stickers, poll), so
/// a local search finds a message by what it shows, not only its text.
pub fn archived_content<'a>(
    text: &str,
    attachment_names: impl IntoIterator<Item = &'a str>,
    embeds: &[Value],
    components: &[Value],
    markers: impl IntoIterator<Item = String>,
) -> String {
    let mut parts: Vec<String> = Vec::new();
    if !text.is_empty() {
        parts.push(text.to_string());
    }
    parts.extend(
        attachment_names
            .into_iter()
            .map(|name| format!("[attachment: {}]", name)),
    );
    parts.extend(embeds.iter().filter_map(embed_text));
    parts.extend(component_lines(components));
    parts.extend(markers);
    parts.join("\n")
}

/// `[embed: title]`, then the embed's author, description, `name: value`
/// fields and footer, one per line. `None` for an embed without text.
fn embed_text(embed: &Value) -> Option<String> {
    let text = |path| non_empty(embed.pointer(path));
    let fields = embed["fields"].as_array().into_iter().flatten().map(|f| {
        let part = |key| f[key].as_str().unwrap_or_default();
        format!("{}: {}", part("name"), part("value"))
    });
    let body: Vec<String> = [text("/author/name"), text("/description")]
        .into_iter()
        .flatten()
        .map(str::to_string)
        .chain(fields)
        .chain(text("/footer/text").map(str::to_string))
        .collect();
    let head = match text("/title") {
        Some(title) => format!("[embed: {title}]"),
        None if body.is_empty() => return None,
        None => "[embed]".to_string(),
    };
    Some([vec![head], body].concat().join("\n"))
}

/// What the components show, top to bottom: text, headings and descriptions
/// as they are, and `[button: label]`, `[select: placeholder]`,
/// `[option: label]` and `[attachment: name]`.
fn component_lines(components: &[Value]) -> Vec<String> {
    let mut lines = Vec::new();
    for c in components {
        let text = |key| non_empty(c.get(key));
        lines.extend(text("content").map(str::to_string));
        // A collapsible's items and a menu's groups have no type; their label
        // is a heading, not a button.
        lines.extend(text("label").map(|s| match c.get("type") {
            Some(_) => format!("[button: {s}]"),
            None => s.to_string(),
        }));
        lines.extend(text("description").map(str::to_string));
        // Only a file component has a name; `attachments` leaves its file out.
        lines.extend(text("name").map(|s| format!("[attachment: {s}]")));
        lines.extend(text("placeholder").map(|s| format!("[select: {s}]")));
        let options = c["options"].as_array().into_iter().flatten();
        lines.extend(
            options
                .filter_map(|o| non_empty(o.get("label")))
                .map(|s| format!("[option: {s}]")),
        );
        for key in ["components", "items", "groups"] {
            if let Some(children) = c[key].as_array() {
                lines.extend(component_lines(children));
            }
        }
        if let Some(accessory) = c.get("accessory") {
            lines.extend(component_lines(std::slice::from_ref(accessory)));
        }
    }
    lines
}

fn non_empty(value: Option<&Value>) -> Option<&str> {
    value?.as_str().filter(|s| !s.is_empty())
}

/// The `markers` of [`archived_content`]: `[forwarded]` with the archived
/// content of each forwarded snapshot, then `[sticker: name]` per sticker and
/// `[poll: question]`.
pub fn content_markers<'a>(
    forwarded: impl IntoIterator<Item = String>,
    sticker_names: impl IntoIterator<Item = &'a str>,
    poll_question: Option<&str>,
) -> Vec<String> {
    let forwarded = forwarded.into_iter().map(|inner| {
        if inner.is_empty() {
            "[forwarded]".to_string()
        } else {
            format!("[forwarded] {inner}")
        }
    });
    let stickers = sticker_names
        .into_iter()
        .map(|name| format!("[sticker: {name}]"));
    let poll = poll_question.map(|question| format!("[poll: {question}]"));
    forwarded.chain(stickers).chain(poll).collect()
}

/// `GET /guilds/{id}?with_counts=true` response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GuildDetailDto {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub owner_id: Option<String>,
    #[serde(default)]
    pub approximate_member_count: Option<u64>,
    #[serde(default)]
    pub approximate_presence_count: Option<u64>,
    pub preferred_locale: Option<String>,
    #[serde(default)]
    pub premium_tier: u32,
    #[serde(default)]
    pub premium_subscription_count: Option<u64>,
    pub icon: Option<String>,
    pub banner: Option<String>,
}

/// `GET /guilds/{id}/members` row.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct GuildMemberDto {
    pub user: Option<AuthorDto>,
    pub nick: Option<String>,
    #[serde(default)]
    pub joined_at: Option<String>,
    #[serde(default)]
    pub roles: Vec<String>,
}

/// Wrapper for the search endpoint's nested response. While a guild is still
/// being indexed, Discord answers 202 with only `code` and `retry_after`.
#[derive(Debug, Clone, Deserialize)]
pub struct SearchResponse {
    #[serde(default)]
    pub messages: Vec<Vec<MessageRaw>>,
    #[serde(default)]
    pub total_results: u64,
    #[serde(default)]
    pub code: Option<u64>,
    #[serde(default)]
    pub retry_after: Option<f64>,
}

/// `GET /guilds/{id}/threads/active` response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ActiveThreadsResponse {
    #[serde(default)]
    pub threads: Vec<ThreadDto>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ThreadDto {
    pub id: String,
    #[serde(default)]
    pub name: Option<String>,
    #[serde(rename = "type", default)]
    pub type_: u32,
    pub parent_id: Option<String>,
    #[serde(default)]
    pub message_count: Option<u64>,
    #[serde(default)]
    pub member_count: Option<u64>,
    pub owner_id: Option<String>,
    #[serde(default)]
    pub thread_metadata: Option<ThreadMetadataDto>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ThreadMetadataDto {
    #[serde(default)]
    pub archived: bool,
    #[serde(default)]
    pub locked: bool,
    #[serde(default)]
    pub auto_archive_duration: Option<u32>,
}

/// `GET /users/@me/relationships` row.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RelationshipDto {
    pub id: String,
    #[serde(rename = "type", default)]
    pub type_: u8,
    pub user: Option<RelationshipUserDto>,
    pub nickname: Option<String>,
    pub since: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RelationshipUserDto {
    pub id: String,
    pub username: String,
    pub global_name: Option<String>,
}

/// `GET /guilds/{id}/roles` row.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct RoleDto {
    pub id: String,
    pub name: String,
    #[serde(default)]
    pub color: u32,
    #[serde(default)]
    pub hoist: bool,
    #[serde(default)]
    pub position: i32,
    #[serde(default)]
    pub permissions: Option<String>,
    #[serde(default)]
    pub managed: bool,
    #[serde(default)]
    pub mentionable: bool,
}

/// `GET /guilds/{id}/emojis` row.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct EmojiDto {
    pub id: Option<String>,
    pub name: Option<String>,
    #[serde(default)]
    pub animated: bool,
    #[serde(default)]
    pub available: bool,
    #[serde(default)]
    pub managed: bool,
    #[serde(default)]
    pub require_colons: bool,
}

/// `GET /users/{id}/profile` response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UserProfileDto {
    pub user: Option<AuthorDto>,
    #[serde(default)]
    pub connected_accounts: Vec<ConnectedAccountDto>,
    pub premium_since: Option<String>,
    #[serde(default)]
    pub premium_type: Option<u32>,
    pub user_profile: Option<UserProfileDataDto>,
    #[serde(default)]
    pub mutual_guilds: Vec<MutualGuildDto>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ConnectedAccountDto {
    pub id: Option<String>,
    pub name: Option<String>,
    #[serde(rename = "type", default)]
    pub type_: Option<String>,
    #[serde(default)]
    pub verified: bool,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct UserProfileDataDto {
    pub bio: Option<String>,
    pub pronouns: Option<String>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct MutualGuildDto {
    pub id: Option<String>,
    pub nick: Option<String>,
}

/// `GET /guilds/{id}/stickers` row.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct StickerDto {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    #[serde(default)]
    pub format_type: u32,
    #[serde(default)]
    pub available: bool,
}

/// `GET /guilds/{id}/audit-logs` response.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuditLogResponse {
    #[serde(default)]
    pub audit_log_entries: Vec<AuditLogEntryDto>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct AuditLogEntryDto {
    pub id: String,
    pub user_id: Option<String>,
    #[serde(default)]
    pub action_type: u32,
    pub target_id: Option<String>,
    pub reason: Option<String>,
}

/// `GET /guilds/{id}/scheduled-events` row.
#[derive(Debug, Clone, Deserialize, Serialize)]
pub struct ScheduledEventDto {
    pub id: String,
    pub name: String,
    pub description: Option<String>,
    pub scheduled_start_time: Option<String>,
    pub scheduled_end_time: Option<String>,
    #[serde(default)]
    pub status: u32,
    #[serde(default)]
    pub entity_type: u32,
    #[serde(default)]
    pub user_count: Option<u64>,
}

/// Full server snapshot for JSON export.
#[derive(Debug, Clone, Serialize)]
pub struct ServerSnapshot {
    pub guild: GuildDetailDto,
    pub channels: Vec<ChannelDto>,
    pub roles: Vec<RoleDto>,
    pub emojis: Vec<EmojiDto>,
    pub stickers: Vec<StickerDto>,
    pub members: Vec<GuildMemberDto>,
    pub threads: Vec<ThreadDto>,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn forwards_stickers_and_polls_are_archived_with_their_text() {
        let raw: MessageRaw = serde_json::from_value(serde_json::json!({
            "id": "1",
            "content": "",
            "timestamp": "2024-01-01T00:00:00+00:00",
            "author": { "id": "2", "username": "a" },
            "message_reference": { "type": 1 },
            "message_snapshots": [{ "message": {
                "content": "original text",
                "attachments": [{ "id": "3", "filename": "a.png", "url": "https://x/a.png" }],
            }}],
            "sticker_items": [{ "id": "4", "name": "wave", "format_type": 1 }],
            "poll": { "question": { "text": "lunch?" }, "answers": [] },
        }))
        .unwrap();
        let stored = StoredMessage::from_raw(&raw, "c");
        assert_eq!(
            stored.content,
            "[forwarded] original text\n[attachment: a.png]\n[sticker: wave]\n[poll: lunch?]"
        );
        assert_eq!(
            stored.attachments.len(),
            1,
            "a forwarded file can be downloaded"
        );
    }

    fn archived(message: Value) -> String {
        let mut raw = serde_json::json!({
            "id": "1",
            "content": "",
            "timestamp": "2024-01-01T00:00:00+00:00",
            "author": { "id": "2", "username": "bot" },
        });
        raw.as_object_mut()
            .unwrap()
            .extend(message.as_object().unwrap().clone());
        StoredMessage::from_raw(&serde_json::from_value(raw).unwrap(), "c").content
    }

    #[test]
    fn a_components_v2_card_is_archived_with_its_text() {
        let card = serde_json::json!([
            { "type": 17, "accent_color": 1, "components": [
                { "type": 10, "content": "**1. Version**" },
                { "type": 14, "divider": true },
                { "type": 1, "components": [
                    { "type": 2, "style": 2, "label": "A. 1.83.1", "custom_id": "a" },
                    { "type": 2, "style": 2, "label": "", "emoji": { "name": "x" }, "custom_id": "b" },
                    { "type": 25, "groups": [{ "label": "More", "components": [
                        { "type": 26, "label": "Kick", "custom_id": "k" },
                    ]}]},
                ]},
                { "type": 24, "items": [{
                    "label": "Fixes", "description": "4 fixes", "expanded": true,
                    "components": [{ "type": 10, "content": "- cows" }],
                }]},
                { "type": 13, "file": { "url": "https://x/r.pdf" }, "name": "r.pdf", "size": 1 },
            ]},
            { "type": 9,
              "components": [{ "type": 10, "content": "section text" }],
              "accessory": { "type": 2, "style": 5, "label": "Open", "url": "https://x" } },
            { "type": 1, "components": [{
                "type": 3, "custom_id": "s", "placeholder": "Pick one",
                "options": [{ "label": "Stage1", "value": "1" }, { "label": "Stage2", "value": "2" }],
            }]},
        ]);
        let text = "**1. Version**\n[button: A. 1.83.1]\nMore\n[button: Kick]\n\
                    Fixes\n4 fixes\n- cows\n[attachment: r.pdf]\n\
                    section text\n[button: Open]\n\
                    [select: Pick one]\n[option: Stage1]\n[option: Stage2]";
        assert_eq!(archived(serde_json::json!({ "components": card })), text);
        assert_eq!(
            archived(serde_json::json!({
                "message_snapshots": [{ "message": {
                    "embeds": [{ "title": "Build" }], "components": card,
                }}],
            })),
            format!("[forwarded] [embed: Build]\n{text}")
        );
    }

    #[test]
    fn an_embed_is_archived_with_all_its_text() {
        let embeds = serde_json::json!([
            {
                "title": "Build", "author": { "name": "ci" }, "description": "passed",
                "fields": [{ "name": "Branch", "value": "main" }], "footer": { "text": "1m" },
            },
            { "title": "Only a title" },
            { "description": "no title" },
            { "type": "image", "url": "https://x/a.png" },
        ]);
        assert_eq!(
            archived(serde_json::json!({ "embeds": embeds })),
            "[embed: Build]\nci\npassed\nBranch: main\n1m\n[embed: Only a title]\n\
             [embed]\nno title"
        );
    }

    #[test]
    fn an_index_not_ready_reply_parses() {
        let reply = r#"{"message":"Index not yet available.","code":110000,"documents_indexed":0,"retry_after":2}"#;
        let resp: SearchResponse = serde_json::from_str(reply).unwrap();
        assert_eq!(resp.code, Some(110_000));
        assert_eq!(resp.retry_after, Some(2.0));
        assert!(resp.messages.is_empty());
    }

    #[test]
    fn only_visible_text_channels_have_a_readable_history() {
        let channel = |type_: u32, flags: u64| ChannelDto {
            id: "1".into(),
            name: None,
            type_,
            position: 0,
            parent_id: None,
            topic: None,
            guild_id: None,
            flags,
        };
        assert!(channel(0, 0).has_readable_history());
        assert!(channel(5, 0).has_readable_history());
        assert!(
            !channel(15, 0).has_readable_history(),
            "a forum has threads only"
        );
        assert!(
            !channel(0, 1 << 17).has_readable_history(),
            "hidden from the account"
        );
    }
}
