//! Discord REST wrappers — read (`Api`) and write (`WriteApi`).
//!
//! Reads go through [`Api`], which wraps `DiscordHttpClient` in a
//! [`ReadOnlyHttp`] newtype exposing only `.get()`. Writes (send, edit,
//! delete, react, pin, typing, DMs) go through [`WriteApi`], which wraps a
//! [`WriteHttp`] newtype exposing the mutating verbs. Keeping the two
//! surfaces in separate types means read-only call sites still cannot reach
//! a write verb by accident — you have to construct a `WriteApi` on purpose.
//!
//! `auth::validate_token` still uses raw `reqwest` directly (NOT
//! through this module) because it must run before a token exists in the
//! resolution chain.

use std::future::Future;
use std::time::Duration;

use anyhow::{anyhow, bail, Context, Result};
use rand::Rng;
use serde::de::DeserializeOwned;
use tracing::debug;

use crate::client::DiscordHttpClient;
use crate::route::Route;

use crate::cli::types::{
    ActiveThreadsResponse, AuditLogResponse, ChannelContext, ChannelDto, EmojiDto, GuildDetailDto,
    GuildMemberDto, GuildSummary, MeResponse, MessageRaw, RelationshipDto, RoleDto,
    ScheduledEventDto, SearchResponse, StickerDto, StoredMessage, UserProfileDto,
};

/// Newtype that exposes ONLY `.get<T>()` from `DiscordHttpClient`.
/// Makes the read-only invariant a compile-time guarantee.
pub struct ReadOnlyHttp {
    inner: DiscordHttpClient,
}

impl ReadOnlyHttp {
    pub fn new(token: &str) -> Self {
        // No X-Super-Properties, as with a `DiscordUser` that does not set
        // one: the library has no default to send, and building one needs
        // the client build number fetched from discord.com on every run.
        Self {
            inner: DiscordHttpClient::new(token, None, false),
        }
    }

    pub async fn get<T: DeserializeOwned>(&self, route: Route<'_>) -> Result<T> {
        self.inner
            .get::<T>(route)
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }
}

/// Parse a Discord snowflake (string of digits) into a u64. Used at the
/// SQLite-TEXT ↔ `Route::GetMessages`-u64 boundary.
pub fn parse_snowflake(s: &str) -> Result<u64> {
    s.parse::<u64>()
        .with_context(|| format!("invalid snowflake id: {:?}", s))
}

/// Validate a message content string doesn't exceed Discord's limits.
pub fn validate_content(content: &str) -> Result<()> {
    const MAX_CONTENT_CHARS: usize = 2000;
    // Discord counts characters, not UTF-8 bytes.
    let chars = content.chars().count();
    if chars > MAX_CONTENT_CHARS {
        return Err(anyhow!(
            "Message content exceeds {MAX_CONTENT_CHARS} characters ({chars} characters)"
        ));
    }
    Ok(())
}

/// Validate emoji format (Unicode, custom emoji name:id, or animated a:name:id).
pub fn validate_emoji(emoji: &str) -> Result<()> {
    // Unicode emoji (typically 1-4 chars, but allow up to 20 for complex family emoji)
    let char_count = emoji.chars().count();
    if char_count <= 20 && !emoji.contains(':') {
        return Ok(()); // Likely Unicode emoji
    }

    // Custom emoji: name:id or a:name:id (animated)
    let parts: Vec<&str> = emoji.split(':').collect();
    match parts.len() {
        2
            // Regular custom emoji: name:id
            if !parts[0].is_empty() => {
                parse_snowflake(parts[1])?;
                return Ok(());
            }
        3 if parts[0] == "a"
            // Animated custom emoji: a:name:id
            && !parts[1].is_empty() => {
                parse_snowflake(parts[2])?;
                return Ok(());
            }
        _ => {}
    }

    Err(anyhow!(
        "Invalid emoji format: expected Unicode emoji, 'name:id', or 'a:name:id' (animated)"
    ))
}

/// Validate a pagination limit is within reasonable bounds.
pub fn validate_limit(limit: u32, max: u32) -> Result<u32> {
    if limit > max {
        tracing::warn!(
            "Limit {} exceeds recommended maximum {}, capping",
            limit,
            max
        );
        Ok(max)
    } else {
        Ok(limit)
    }
}

/// Best-effort MIME type from a file extension, used when attaching files to
/// outgoing messages. Falls back to `application/octet-stream` for anything
/// unrecognized (Discord still accepts the upload).
fn guess_mime(path: &std::path::Path) -> &'static str {
    match path
        .extension()
        .and_then(|e| e.to_str())
        .map(|e| e.to_ascii_lowercase())
        .as_deref()
    {
        Some("png") => "image/png",
        Some("jpg") | Some("jpeg") => "image/jpeg",
        Some("gif") => "image/gif",
        Some("webp") => "image/webp",
        Some("apng") => "image/apng",
        Some("bmp") => "image/bmp",
        Some("svg") => "image/svg+xml",
        Some("mp4") => "video/mp4",
        Some("webm") => "video/webm",
        Some("mov") => "video/quicktime",
        Some("mp3") => "audio/mpeg",
        Some("ogg") => "audio/ogg",
        Some("wav") => "audio/wav",
        Some("pdf") => "application/pdf",
        Some("json") => "application/json",
        Some("txt") | Some("log") => "text/plain",
        Some("csv") => "text/csv",
        Some("zip") => "application/zip",
        _ => "application/octet-stream",
    }
}

/// The largest attachment any account can upload (Nitro), 500 MiB. The
/// account's own limit depends on its plan and the guild's boosts, so
/// Discord reports a file under this that is still too large.
const MAX_UPLOAD_BYTES: u64 = 500 * 1024 * 1024;

/// Read a file and build its `attachments[]` metadata entry plus the matching
/// `files[i]` multipart part. Returns `(metadata, part_name, part)`. Validates
/// the file exists/readable and has a usable filename, failing fast otherwise.
fn build_file_part(
    index: usize,
    path: &std::path::Path,
) -> Result<(serde_json::Value, String, reqwest::multipart::Part)> {
    // Checked before reading: the whole file is held in memory.
    let size = std::fs::metadata(path)
        .with_context(|| format!("reading attachment {}", path.display()))?
        .len();
    if size > MAX_UPLOAD_BYTES {
        bail!(
            "attachment {} is {} MiB; Discord takes at most 500 MiB per file",
            path.display(),
            size / (1024 * 1024)
        );
    }
    let bytes =
        std::fs::read(path).with_context(|| format!("reading attachment {}", path.display()))?;
    let filename = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("invalid attachment filename: {}", path.display()))?
        .to_string();
    let meta = serde_json::json!({ "id": index, "filename": filename });
    let part = reqwest::multipart::Part::bytes(bytes)
        .file_name(filename)
        .mime_str(guess_mime(path))
        .map_err(|e| anyhow!(e.to_string()))?;
    Ok((meta, format!("files[{}]", index), part))
}

/// Optional send-time message options, mirroring the controls the official
/// client exposes (TTS, silent/suppress-notifications, suppress-embeds,
/// idempotency nonce, and disabling all mention pings).
#[derive(Default, Clone, Debug)]
pub struct MessageOptions {
    pub tts: bool,
    /// SUPPRESS_NOTIFICATIONS (1 << 12) — "silent" message.
    pub silent: bool,
    /// SUPPRESS_EMBEDS (1 << 2) — hide link/embed unfurls.
    pub suppress_embeds: bool,
    pub nonce: Option<String>,
    /// Send `allowed_mentions: { parse: [] }` so the message pings no one.
    pub suppress_mentions: bool,
}

impl MessageOptions {
    /// Compute the message `flags` bitfield from the boolean options.
    pub fn flags(&self) -> u64 {
        let mut flags = 0u64;
        if self.suppress_embeds {
            flags |= 1 << 2;
        }
        if self.silent {
            flags |= 1 << 12;
        }
        flags
    }

    /// Apply tts/flags/nonce/allowed_mentions to an already-built message body.
    pub fn apply(&self, body: &mut serde_json::Value) {
        body["tts"] = serde_json::json!(self.tts);
        body["flags"] = serde_json::json!(self.flags());
        if let Some(n) = &self.nonce {
            body["nonce"] = serde_json::json!(n);
            // Without it Discord only echoes the nonce back and posts a duplicate.
            body["enforce_nonce"] = serde_json::json!(true);
        }
        if self.suppress_mentions {
            body["allowed_mentions"] = serde_json::json!({ "parse": [] });
        }
    }
}

/// Result of a paginated message fetch.
///
/// `hit_limit` is true when the loop exited because `limit` was reached
/// rather than because Discord returned a short page — callers should
/// surface this so users know to re-run with a larger `-n`.
pub struct FetchedPage {
    pub messages: Vec<StoredMessage>,
    pub hit_limit: bool,
    pub oldest_msg_id: Option<String>,
}

pub struct Api {
    http: ReadOnlyHttp,
}

impl Api {
    pub fn new(token: &str) -> Self {
        Self {
            http: ReadOnlyHttp::new(token),
        }
    }

    pub async fn get_me(&self) -> Result<MeResponse> {
        self.http.get::<MeResponse>(Route::GetMe).await
    }

    pub async fn list_guilds(&self) -> Result<Vec<GuildSummary>> {
        self.http
            .get::<Vec<GuildSummary>>(Route::GetCurrentUserGuilds)
            .await
    }

    /// Every channel of a guild (threads are not listed), sorted by `position`.
    pub async fn list_guild_channels(&self, guild_id: &str) -> Result<Vec<ChannelDto>> {
        let gid = parse_snowflake(guild_id)?;
        let mut chans: Vec<ChannelDto> = self
            .http
            .get::<Vec<ChannelDto>>(Route::GetGuildChannels { guild_id: gid })
            .await?;
        chans.sort_by_key(|c| c.position);
        Ok(chans)
    }

    /// Lists text-class channels (types 0/5/15) sorted by `position`,
    /// leaving out the ones hidden from the account, whose real name and
    /// messages it cannot see.
    pub async fn list_text_channels(&self, guild_id: &str) -> Result<Vec<ChannelDto>> {
        let mut chans = self.list_guild_channels(guild_id).await?;
        chans.retain(|c| matches!(c.type_, 0 | 5 | 15) && !c.is_hidden());
        Ok(chans)
    }

    /// Paginated message fetch with jittered sleep between pages.
    /// `after` is a snowflake string; converted to u64 at the boundary.
    pub async fn fetch_messages(
        &self,
        channel_id: &str,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<StoredMessage>> {
        let page = self
            .fetch_messages_page(
                channel_id,
                after,
                None,
                limit,
                &ChannelContext::default(),
                |_| Ok(()),
            )
            .await?;
        Ok(page.messages)
    }

    /// Paginated fetch with optional `before` cursor (for backfill) and
    /// caller-supplied channel context (so rows arrive pre-annotated).
    ///
    /// Each page goes to `store`, oldest message first, before the next one
    /// is requested, so a failure part-way loses at most the page in flight.
    /// The returned messages are all pages, oldest first.
    pub async fn fetch_messages_page(
        &self,
        channel_id: &str,
        after: Option<&str>,
        before: Option<&str>,
        limit: u32,
        ctx: &ChannelContext,
        store: impl FnMut(&[StoredMessage]) -> Result<()>,
    ) -> Result<FetchedPage> {
        let cid = parse_snowflake(channel_id)?;
        let after = after.map(parse_snowflake).transpose()?;
        let before = before.map(parse_snowflake).transpose()?;
        let fetch = |after: Option<u64>, before: Option<u64>, batch_limit: u32| async move {
            debug!(
                "fetch_messages: channel={} after={:?} before={:?} limit={}",
                channel_id, after, before, batch_limit
            );
            let route = Route::GetMessages {
                channel_id: cid,
                limit: Some(batch_limit),
                before,
                after,
            };
            let page: Vec<MessageRaw> = self.http.get::<Vec<MessageRaw>>(route).await?;
            Ok(page
                .iter()
                .map(|raw| StoredMessage::from_raw_with_ctx(raw, channel_id, ctx))
                .collect())
        };
        paginate(after, before, limit, fetch, store).await
    }

    /// One-shot single-channel fetch — used to populate channel name when
    /// resolving metadata.
    pub async fn get_channel(&self, channel_id: &str) -> Result<ChannelDto> {
        let cid = parse_snowflake(channel_id)?;
        self.http
            .get::<ChannelDto>(Route::GetChannel { channel_id: cid })
            .await
    }

    /// Look up a channel's parent guild + names. Returns
    /// `Ok(ChannelContext { guild_id: None, .. })` for DMs and group DMs.
    /// Errors propagate — callers must NOT silently `unwrap_or_default()`,
    /// otherwise rows lose all metadata.
    ///
    /// One request for a DM, two for a guild channel or thread. When only
    /// the second fails, it warns and leaves out the guild name.
    pub async fn resolve_channel_context(&self, channel_id: &str) -> Result<ChannelContext> {
        let chan = self.get_channel(channel_id).await?;
        let guild_name = match chan.guild_id.as_deref() {
            Some(gid) => {
                let route = Route::GetGuild {
                    guild_id: parse_snowflake(gid)?,
                    with_counts: false,
                };
                match self.http.get::<GuildSummary>(route).await {
                    Ok(guild) => Some(guild.name),
                    Err(e) => {
                        crate::cli::output::warn(&format!(
                            "could not fetch the name of guild {gid} ({e}); rows will lack it"
                        ));
                        None
                    }
                }
            }
            None => None,
        };
        Ok(ChannelContext {
            guild_id: chan.guild_id,
            guild_name,
            channel_name: chan.name,
        })
    }

    pub async fn get_guild_info(&self, guild_id: &str) -> Result<GuildDetailDto> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<GuildDetailDto>(Route::GetGuild {
                guild_id: gid,
                with_counts: true,
            })
            .await
    }

    pub async fn list_guild_members(
        &self,
        guild_id: &str,
        limit: u32,
    ) -> Result<Vec<GuildMemberDto>> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<Vec<GuildMemberDto>>(Route::GetGuildMembers {
                guild_id: gid,
                limit: limit.min(1000),
            })
            .await
    }

    /// Every member of a guild, paged with `after` (1000 per request).
    pub async fn list_all_guild_members(&self, guild_id: &str) -> Result<Vec<GuildMemberDto>> {
        const PAGE: usize = 1000;
        let gid = parse_snowflake(guild_id)?;
        let mut members: Vec<GuildMemberDto> = Vec::new();
        // Discord's cursor is the highest user id of the previous page.
        let mut after: u64 = 0;
        loop {
            let path = format!("guilds/{gid}/members?limit={PAGE}&after={after}");
            let page: Vec<GuildMemberDto> = self.http.get(Route::Custom(path.into())).await?;
            let full = page.len() == PAGE;
            let highest = page
                .iter()
                .filter_map(|m| m.user.as_ref()?.id.parse::<u64>().ok())
                .max();
            members.extend(page);
            match highest {
                Some(id) if full && id > after => after = id,
                _ => return Ok(members),
            }
        }
    }

    /// One search request. While Discord is still indexing the guild it
    /// answers 202 with code 110000 and `retry_after`; that is waited out a
    /// few times before giving up with a clear error.
    async fn search(&self, route: Route<'_>) -> Result<SearchResponse> {
        const INDEX_NOT_READY: u64 = 110_000;
        const MAX_WAITS: u32 = 3;
        let mut waits = 0;
        loop {
            let resp: SearchResponse = self.http.get(route.clone()).await?;
            if resp.code != Some(INDEX_NOT_READY) {
                return Ok(resp);
            }
            let wait = resp.retry_after.unwrap_or(0.0).clamp(1.0, 10.0);
            if waits == MAX_WAITS {
                bail!("Discord is still indexing this guild for search; try again in {wait:.0}s");
            }
            waits += 1;
            debug!("search index not ready, waiting {wait}s");
            tokio::time::sleep(Duration::from_secs_f64(wait)).await;
        }
    }

    pub async fn search_guild_messages(
        &self,
        guild_id: &str,
        content: &str,
        channel_id: Option<&str>,
        limit: u32,
    ) -> Result<Vec<StoredMessage>> {
        let gid = parse_snowflake(guild_id)?;
        let cid = channel_id.map(parse_snowflake).transpose()?;
        let resp = self
            .search(Route::SearchGuildMessages {
                guild_id: gid,
                content,
                channel_id: cid,
                limit: Some(limit.min(25)),
            })
            .await?;

        let mut results = Vec::new();
        for group in &resp.messages {
            for raw in group {
                let ch = raw.channel_id.as_deref().unwrap_or("");
                results.push(StoredMessage::from_raw(raw, ch));
            }
        }
        Ok(results)
    }

    /// Remote guild search with the full filter set the official client
    /// exposes: `content`, `author_id`, `mentions`, `has:` (link/embed/file/
    /// image/video/sound), `channel_id`, `pinned`, and `before`/`after`
    /// snowflake cursors. All are optional. Builds the query manually since the
    /// typed `SearchGuildMessages` route only carries `content`. Discord
    /// returns at most 25 hits per request, so larger limits page with
    /// `offset` (which Discord caps at 9975).
    #[allow(clippy::too_many_arguments)]
    pub async fn search_guild_messages_advanced(
        &self,
        guild_id: &str,
        content: Option<&str>,
        channel_id: Option<&str>,
        author_id: Option<&str>,
        mentions: Option<&str>,
        has: Option<&str>,
        pinned: Option<bool>,
        before: Option<&str>,
        after: Option<&str>,
        limit: u32,
    ) -> Result<Vec<StoredMessage>> {
        let gid = parse_snowflake(guild_id)?;
        let mut params: Vec<String> = Vec::new();
        if let Some(c) = content {
            params.push(format!("content={}", urlencoding::encode(c)));
        }
        if let Some(cid) = channel_id {
            parse_snowflake(cid)?;
            params.push(format!("channel_id={}", cid));
        }
        if let Some(a) = author_id {
            parse_snowflake(a)?;
            params.push(format!("author_id={}", a));
        }
        if let Some(m) = mentions {
            parse_snowflake(m)?;
            params.push(format!("mentions={}", m));
        }
        if let Some(h) = has {
            params.push(format!("has={}", urlencoding::encode(h)));
        }
        if let Some(p) = pinned {
            params.push(format!("pinned={}", p));
        }
        if let Some(b) = before {
            parse_snowflake(b)?;
            params.push(format!("max_id={}", b));
        }
        if let Some(a) = after {
            parse_snowflake(a)?;
            params.push(format!("min_id={}", a));
        }
        const PAGE: u64 = 25;
        const MAX_OFFSET: u64 = 9975;
        let filters: String = params.iter().map(|p| format!("&{p}")).collect();
        let limit = u64::from(limit);
        let mut results = Vec::new();
        let mut offset: u64 = 0;
        while offset < limit && offset <= MAX_OFFSET {
            let page_size = (limit - offset).min(PAGE);
            let url =
                format!("guilds/{gid}/messages/search?limit={page_size}&offset={offset}{filters}");
            let resp = self.search(Route::Custom(url.into())).await?;
            let hits = resp.messages.len() as u64;
            for group in &resp.messages {
                for raw in group {
                    let ch = raw.channel_id.as_deref().unwrap_or("");
                    results.push(StoredMessage::from_raw(raw, ch));
                }
            }
            offset += hits;
            if hits < page_size || offset >= resp.total_results {
                break;
            }
            polite_pause().await;
        }
        Ok(results)
    }

    pub async fn get_pins(&self, channel_id: &str) -> Result<Vec<MessageRaw>> {
        let cid = parse_snowflake(channel_id)?;
        self.http
            .get::<Vec<MessageRaw>>(Route::GetPins { channel_id: cid })
            .await
    }

    pub async fn get_active_threads(&self, guild_id: &str) -> Result<ActiveThreadsResponse> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<ActiveThreadsResponse>(Route::GetActiveThreads { guild_id: gid })
            .await
    }

    pub async fn get_relationships(&self) -> Result<Vec<RelationshipDto>> {
        self.http
            .get::<Vec<RelationshipDto>>(Route::GetRelationships)
            .await
    }

    pub async fn get_guild_roles(&self, guild_id: &str) -> Result<Vec<RoleDto>> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<Vec<RoleDto>>(Route::GetGuildRoles { guild_id: gid })
            .await
    }

    pub async fn get_guild_emojis(&self, guild_id: &str) -> Result<Vec<EmojiDto>> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<Vec<EmojiDto>>(Route::GetGuildEmojis { guild_id: gid })
            .await
    }

    pub async fn get_user_profile(&self, user_id: &str) -> Result<UserProfileDto> {
        let uid = parse_snowflake(user_id)?;
        self.http
            .get::<UserProfileDto>(Route::GetUserProfile {
                user_id: uid,
                guild_id: None,
            })
            .await
    }

    pub async fn get_guild_stickers(&self, guild_id: &str) -> Result<Vec<StickerDto>> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<Vec<StickerDto>>(Route::GetGuildStickers { guild_id: gid })
            .await
    }

    pub async fn get_guild_audit_logs(
        &self,
        guild_id: &str,
        limit: u8,
    ) -> Result<AuditLogResponse> {
        self.get_guild_audit_logs_filtered(guild_id, limit, None, None, None, None)
            .await
    }

    /// Audit log with optional `user_id`, `action_type`, and `before`/`after`
    /// snowflake cursors. All filters map to documented query params.
    pub async fn get_guild_audit_logs_filtered(
        &self,
        guild_id: &str,
        limit: u8,
        user_id: Option<&str>,
        action_type: Option<u32>,
        before: Option<&str>,
        after: Option<&str>,
    ) -> Result<AuditLogResponse> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<AuditLogResponse>(Route::GetGuildAuditLogs {
                guild_id: gid,
                user_id: user_id.map(parse_snowflake).transpose()?,
                action_type,
                before: before.map(parse_snowflake).transpose()?,
                after: after.map(parse_snowflake).transpose()?,
                limit: Some(limit.min(100)),
            })
            .await
    }

    pub async fn get_scheduled_events(&self, guild_id: &str) -> Result<Vec<ScheduledEventDto>> {
        let gid = parse_snowflake(guild_id)?;
        self.http
            .get::<Vec<ScheduledEventDto>>(Route::GetGuildScheduledEvents {
                guild_id: gid,
                with_user_count: false,
            })
            .await
    }

    pub async fn resolve_guild_id(&self, guild: &str) -> Result<String> {
        if guild.chars().all(|c| c.is_ascii_digit()) {
            return Ok(guild.to_string());
        }
        let guilds = self.list_guilds().await?;
        pick_guild(&guilds, guild)
    }
}

/// The id of the guild `name` refers to: the one whose name matches it
/// exactly (ignoring case), else the one whose name contains it.
fn pick_guild(guilds: &[GuildSummary], name: &str) -> Result<String> {
    let needle = name.to_lowercase();
    let mut matches: Vec<&GuildSummary> = guilds
        .iter()
        .filter(|g| g.name.to_lowercase() == needle)
        .collect();
    if matches.is_empty() {
        matches = guilds
            .iter()
            .filter(|g| g.name.to_lowercase().contains(&needle))
            .collect();
    }
    match matches.as_slice() {
        [] => Err(anyhow!("Guild '{}' not found.", name)),
        [guild] => Ok(guild.id.clone()),
        many => {
            let names: Vec<&str> = many.iter().map(|g| g.name.as_str()).collect();
            Err(anyhow!(
                "{} guilds match '{}': {}. Use a guild ID instead.",
                many.len(),
                name,
                names.join(", ")
            ))
        }
    }
}

/// Jittered pause between the requests of a multi-page read.
async fn polite_pause() {
    let sleep_ms = rand::rng().random_range(300u64..1000u64);
    tokio::time::sleep(Duration::from_millis(sleep_ms)).await;
}

/// The paging loop of [`Api::fetch_messages_page`]. `fetch` gets the
/// `after` and `before` cursors and a page size, and returns that page.
async fn paginate<Page: Future<Output = Result<Vec<StoredMessage>>>>(
    mut after: Option<u64>,
    mut before: Option<u64>,
    limit: u32,
    mut fetch: impl FnMut(Option<u64>, Option<u64>, u32) -> Page,
    mut store: impl FnMut(&[StoredMessage]) -> Result<()>,
) -> Result<FetchedPage> {
    // With `after`, walk forward and leave `before` out.
    let forward = after.is_some();
    if forward {
        before = None;
    }
    let mut all: Vec<StoredMessage> = Vec::new();
    let mut remaining = limit;
    let mut hit_limit = false;
    let mut oldest_id: Option<u64> = None;

    while remaining > 0 {
        let batch_limit = remaining.min(100);
        let mut page = fetch(after, before, batch_limit).await?;
        if page.is_empty() {
            break;
        }
        // Discord returns newest-first, or oldest-first with `after=`.
        page.sort_by_key(|m| m.msg_id.parse::<u128>().unwrap_or(0));
        store(&page)?;
        let page_len = page.len() as u32;
        remaining = remaining.saturating_sub(page_len);

        let ids = page.iter().filter_map(|m| m.msg_id.parse::<u64>().ok());
        let min_id_in_page = ids.clone().min();
        let max_id_in_page = ids.max();
        // `oldest_msg_id` is the resume cursor for *backward* pagination
        // (`dc history`). A forward sync's minimum is the *start* of its
        // window, not the tail to resume from.
        if !forward {
            if let Some(min) = min_id_in_page {
                oldest_id = Some(oldest_id.map_or(min, |o| o.min(min)));
            }
        }
        all.extend(page);

        if page_len < batch_limit {
            break;
        }
        if remaining == 0 {
            // We exited because `limit` ran out; tell the caller.
            hit_limit = true;
            break;
        }
        if forward {
            after = max_id_in_page;
        } else {
            before = min_id_in_page;
        }
        polite_pause().await;
    }

    all.sort_by_key(|m| m.msg_id.parse::<u128>().unwrap_or(0));
    Ok(FetchedPage {
        messages: all,
        hit_limit,
        oldest_msg_id: oldest_id.map(|n| n.to_string()),
    })
}

/// Newtype that exposes the mutating verbs of `DiscordHttpClient`.
///
/// Separate from [`ReadOnlyHttp`] so read-only command code can't reach a
/// write verb by accident — a `WriteApi` has to be constructed deliberately.
pub struct WriteHttp {
    inner: DiscordHttpClient,
}

impl WriteHttp {
    pub fn new(token: &str) -> Self {
        Self {
            inner: DiscordHttpClient::new(token, None, false),
        }
    }

    /// `true` for `Bot `/`Bearer ` tokens. User-account fingerprint fields
    /// (e.g. `mobile_network_type`) must be omitted under these.
    fn is_application_token(&self) -> bool {
        self.inner.is_application_token()
    }

    async fn post<T: DeserializeOwned>(
        &self,
        route: Route<'_>,
        body: serde_json::Value,
    ) -> Result<T> {
        self.inner
            .post::<T, _>(route, body)
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }

    async fn patch<T: DeserializeOwned>(
        &self,
        route: Route<'_>,
        body: serde_json::Value,
    ) -> Result<T> {
        self.inner
            .patch::<T, _>(route, body)
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }

    async fn delete(&self, route: Route<'_>) -> Result<()> {
        self.inner
            .delete(route)
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }

    async fn put_empty(&self, route: Route<'_>) -> Result<()> {
        self.inner
            .put_empty(route)
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }

    async fn post_empty(&self, route: Route<'_>) -> Result<()> {
        self.inner
            .post_empty(route)
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }
}

/// Write-capable Discord REST wrapper used by the interactive client
/// commands (send, edit, delete, react, pin, typing, DMs).
pub struct WriteApi {
    http: WriteHttp,
}

impl WriteApi {
    pub fn new(token: &str) -> Self {
        Self {
            http: WriteHttp::new(token),
        }
    }

    /// Send a message to a channel. `reply_to`, when set, makes this a reply
    /// (Discord `message_reference`). `sticker_ids`, when non-empty, attaches
    /// up to 3 stickers (caller must pre-validate count and snowflakes).
    /// Returns the created message.
    pub async fn send_message(
        &self,
        channel_id: &str,
        content: &str,
        reply_to: Option<&str>,
        sticker_ids: &[String],
        opts: &MessageOptions,
    ) -> Result<MessageRaw> {
        let cid = parse_snowflake(channel_id)?;
        let mut body = serde_json::json!({ "content": content });
        opts.apply(&mut body);
        // User-account tokens mimic the mobile client; bot endpoints reject
        // this field (HTTP 403 code 40333). Mirror the library's split.
        if !self.is_application_token() {
            body["mobile_network_type"] = serde_json::json!("unknown");
        }
        if let Some(mid) = reply_to {
            parse_snowflake(mid)?; // validate
            body["message_reference"] = serde_json::json!({ "message_id": mid });
        }
        if !sticker_ids.is_empty() {
            body["sticker_ids"] = serde_json::json!(sticker_ids);
        }
        self.http
            .post::<MessageRaw>(Route::CreateMessage { channel_id: cid }, body)
            .await
    }

    /// Send a message to a channel with one or more file attachments.
    ///
    /// Builds a `multipart/form-data` body: a `payload_json` part holding the
    /// message JSON (including an `attachments` array referencing each file by
    /// index + filename) plus `files[i]` parts carrying the raw bytes. Mirrors
    /// the user-token `mobile_network_type` handling of [`send_message`].
    /// `sticker_ids`, when non-empty, are included in the payload_json.
    pub async fn send_message_with_files(
        &self,
        channel_id: &str,
        content: &str,
        reply_to: Option<&str>,
        files: &[std::path::PathBuf],
        sticker_ids: &[String],
        opts: &MessageOptions,
    ) -> Result<serde_json::Value> {
        parse_snowflake(channel_id)?;
        let mut body = serde_json::json!({ "content": content });
        opts.apply(&mut body);
        if !self.is_application_token() {
            body["mobile_network_type"] = serde_json::json!("unknown");
        }
        if let Some(mid) = reply_to {
            parse_snowflake(mid)?; // validate
            body["message_reference"] = serde_json::json!({ "message_id": mid });
        }
        if !sticker_ids.is_empty() {
            body["sticker_ids"] = serde_json::json!(sticker_ids);
        }
        self.post_message_with_files(channel_id, body, files).await
    }

    /// Open a DM with a user and send `content` plus file attachments to it.
    pub async fn send_dm_with_files(
        &self,
        recipient_id: &str,
        content: &str,
        files: &[std::path::PathBuf],
    ) -> Result<serde_json::Value> {
        let dm = self.create_dm(recipient_id).await?;
        self.send_message_with_files(
            &dm.id,
            content,
            None,
            files,
            &[],
            &MessageOptions::default(),
        )
        .await
    }

    /// Build a `channels/{id}/messages` multipart request from an already-built
    /// message `body` and a list of files, injecting the `attachments` array.
    ///
    /// Shared by the file-aware send/DM/embed paths. Validates that every file
    /// exists and is readable, failing fast with a clear error otherwise.
    pub(crate) async fn post_message_with_files(
        &self,
        channel_id: &str,
        mut body: serde_json::Value,
        files: &[std::path::PathBuf],
    ) -> Result<serde_json::Value> {
        let mut attachments = Vec::with_capacity(files.len());
        let mut form = reqwest::multipart::Form::new();
        for (i, path) in files.iter().enumerate() {
            let (meta, name, part) = build_file_part(i, path)?;
            attachments.push(meta);
            form = form.part(name, part);
        }
        body["attachments"] = serde_json::Value::Array(attachments);
        self.send_message_multipart(channel_id, body, form).await
    }

    /// Send a voice message: a single audio attachment carrying `duration_secs`
    /// and a base64 `waveform`, with the message `flags` bit set to mark it a
    /// voice message (IS_VOICE_MESSAGE = 8192). Uploaded via the same multipart
    /// machinery as [`post_message_with_files`].
    ///
    /// `waveform` must already be base64-encoded (the CLI generates a short
    /// placeholder when the user does not supply one).
    pub async fn send_voice_message(
        &self,
        channel_id: &str,
        file: &std::path::Path,
        duration_secs: f64,
        waveform: &str,
    ) -> Result<serde_json::Value> {
        parse_snowflake(channel_id)?;
        let (mut meta, name, part) = build_file_part(0, file)?;
        meta["duration_secs"] = serde_json::json!(duration_secs);
        meta["waveform"] = serde_json::json!(waveform);

        let mut body = serde_json::json!({
            "content": "",
            "flags": 8192,
            "attachments": [meta],
        });
        if !self.is_application_token() {
            body["mobile_network_type"] = serde_json::json!("unknown");
        }

        let form = reqwest::multipart::Form::new().part(name, part);
        self.send_message_multipart(channel_id, body, form).await
    }

    /// Attach `payload_json` to a multipart `form` and POST it to the channel's
    /// messages endpoint. Shared tail of the file/voice send paths.
    async fn send_message_multipart(
        &self,
        channel_id: &str,
        body: serde_json::Value,
        form: reqwest::multipart::Form,
    ) -> Result<serde_json::Value> {
        let form = form.text(
            "payload_json",
            serde_json::to_string(&body).map_err(|e| anyhow!(e.to_string()))?,
        );
        self.raw()
            .post_raw_multipart::<serde_json::Value>(
                format!("channels/{}/messages", channel_id),
                form,
            )
            .await
            .map_err(|e| anyhow!(e.to_string()))
    }

    /// Edit a message you authored. Returns the updated message.
    pub async fn edit_message(
        &self,
        channel_id: &str,
        message_id: &str,
        content: &str,
    ) -> Result<MessageRaw> {
        let cid = parse_snowflake(channel_id)?;
        let mid = parse_snowflake(message_id)?;
        let body = serde_json::json!({ "content": content });
        self.http
            .patch::<MessageRaw>(
                Route::EditMessage {
                    channel_id: cid,
                    message_id: mid,
                },
                body,
            )
            .await
    }

    /// Delete a message.
    pub async fn delete_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        let cid = parse_snowflake(channel_id)?;
        let mid = parse_snowflake(message_id)?;
        self.http
            .delete(Route::DeleteMessage {
                channel_id: cid,
                message_id: mid,
            })
            .await
    }

    /// Add a reaction (`@me`). `emoji` is a raw unicode emoji (e.g. `👍`) or a
    /// custom-emoji `name:id`; it is percent-encoded for the URL path.
    /// When `burst` is `true`, sends a super (burst) reaction (`type=1`).
    pub async fn add_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
        burst: bool,
    ) -> Result<()> {
        let cid = parse_snowflake(channel_id)?;
        let mid = parse_snowflake(message_id)?;
        let encoded = urlencoding::encode(emoji).into_owned();
        if burst {
            self.http
                .put_empty(Route::Custom(
                    format!(
                        "channels/{}/messages/{}/reactions/{}/@me?location=Message&type=1",
                        cid, mid, encoded
                    )
                    .into(),
                ))
                .await
        } else {
            self.http
                .put_empty(Route::AddReaction {
                    channel_id: cid,
                    message_id: mid,
                    emoji: &encoded,
                })
                .await
        }
    }

    /// Remove your own reaction.
    pub async fn remove_reaction(
        &self,
        channel_id: &str,
        message_id: &str,
        emoji: &str,
    ) -> Result<()> {
        let cid = parse_snowflake(channel_id)?;
        let mid = parse_snowflake(message_id)?;
        let encoded = urlencoding::encode(emoji).into_owned();
        self.http
            .delete(Route::RemoveOwnReaction {
                channel_id: cid,
                message_id: mid,
                emoji: &encoded,
            })
            .await
    }

    /// Pin a message in a channel.
    pub async fn pin_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        let cid = parse_snowflake(channel_id)?;
        let mid = parse_snowflake(message_id)?;
        self.http
            .put_empty(Route::PinMessage {
                channel_id: cid,
                message_id: mid,
            })
            .await
    }

    /// Unpin a message.
    pub async fn unpin_message(&self, channel_id: &str, message_id: &str) -> Result<()> {
        let cid = parse_snowflake(channel_id)?;
        let mid = parse_snowflake(message_id)?;
        self.http
            .delete(Route::UnpinMessage {
                channel_id: cid,
                message_id: mid,
            })
            .await
    }

    /// Fire the typing indicator for a channel (lasts ~10s server-side).
    pub async fn trigger_typing(&self, channel_id: &str) -> Result<()> {
        let cid = parse_snowflake(channel_id)?;
        self.http
            .post_empty(Route::TriggerTyping { channel_id: cid })
            .await
    }

    /// Open (or fetch) the DM channel with a user. Returns the DM channel.
    pub async fn create_dm(&self, recipient_id: &str) -> Result<ChannelDto> {
        parse_snowflake(recipient_id)?; // validate
        let body = serde_json::json!({ "recipients": [recipient_id] });
        self.http.post::<ChannelDto>(Route::CreateDm, body).await
    }

    /// Open a DM with a user and send `content` to it. Returns the message.
    pub async fn send_dm(&self, recipient_id: &str, content: &str) -> Result<MessageRaw> {
        let dm = self.create_dm(recipient_id).await?;
        self.send_message(&dm.id, content, None, &[], &MessageOptions::default())
            .await
    }

    /// Fresh signed URLs for up to 50 attachment links
    /// (`POST /attachments/refresh-urls`). Stored CDN URLs expire about a day
    /// after they were fetched. Returns `(original, refreshed)` pairs.
    pub async fn refresh_attachment_urls(&self, urls: &[String]) -> Result<Vec<(String, String)>> {
        #[derive(serde::Deserialize)]
        struct Refreshed {
            original: String,
            refreshed: String,
        }
        #[derive(serde::Deserialize)]
        struct Response {
            refreshed_urls: Vec<Refreshed>,
        }
        let body = serde_json::json!({ "attachment_urls": urls });
        let response: Response = self
            .http
            .post(Route::Custom("attachments/refresh-urls".into()), body)
            .await?;
        Ok(response
            .refreshed_urls
            .into_iter()
            .map(|r| (r.original, r.refreshed))
            .collect())
    }

    /// Raw HTTP handle for the per-domain write modules in `cli/api_*.rs`.
    ///
    /// These modules add `impl WriteApi` blocks that reach arbitrary endpoints
    /// via [`Route::Custom`]. Returns `crate::error::Result` (DiscordError);
    /// map to `anyhow` at the call site with `.map_err(|e| anyhow!(e.to_string()))`.
    /// `cli/api_*.rs` is the only place (besides this file) where raw write
    /// verbs are allowed — see `tests/readonly.rs`.
    pub(crate) fn raw(&self) -> &DiscordHttpClient {
        &self.http.inner
    }

    /// `true` for `Bot `/`Bearer ` tokens — omit user-account fingerprint
    /// fields (e.g. `mobile_network_type`) under these. `pub(crate)` so the
    /// per-domain write modules in `cli/api_*.rs` can reach it (the underlying
    /// [`WriteHttp`] method is private to this module).
    pub(crate) fn is_application_token(&self) -> bool {
        self.http.is_application_token()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_snowflake_ok() {
        assert_eq!(
            parse_snowflake("123456789012345678").unwrap(),
            123456789012345678u64
        );
    }

    #[test]
    fn parse_snowflake_err() {
        assert!(parse_snowflake("not-a-number").is_err());
        assert!(parse_snowflake("").is_err());
    }

    #[test]
    fn content_limit_counts_characters_not_bytes() {
        let vietnamese = "ệ".repeat(2000);
        assert!(vietnamese.len() > 2000, "3 bytes per character");
        assert!(validate_content(&vietnamese).is_ok());
        assert!(validate_content(&"ệ".repeat(2001)).is_err());
    }

    #[test]
    fn a_nonce_is_enforced() {
        let opts = MessageOptions {
            nonce: Some("abc".into()),
            ..MessageOptions::default()
        };
        let mut body = serde_json::json!({});
        opts.apply(&mut body);
        assert_eq!(body["nonce"], "abc");
        assert_eq!(
            body["enforce_nonce"], true,
            "otherwise Discord does not de-duplicate"
        );
    }

    fn guild(id: &str, name: &str) -> GuildSummary {
        GuildSummary {
            id: id.into(),
            name: name.into(),
            owner: false,
        }
    }

    #[test]
    fn an_exact_guild_name_beats_a_longer_one_containing_it() {
        let guilds = [guild("1", "Rust"), guild("2", "Rust Vietnam")];
        assert_eq!(pick_guild(&guilds, "rust").unwrap(), "1");
        assert_eq!(pick_guild(&guilds, "viet").unwrap(), "2");
        assert!(pick_guild(&guilds, "ru").is_err(), "two partial matches");
        assert!(pick_guild(&guilds, "go").is_err());
    }

    fn messages(ids: impl Iterator<Item = u64>) -> Vec<StoredMessage> {
        ids.map(|id| StoredMessage {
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
        })
        .collect()
    }

    #[tokio::test]
    async fn each_page_is_stored_before_the_next_request() {
        let mut calls = Vec::new();
        let mut stored: Vec<String> = Vec::new();
        let result = paginate(
            None,
            Some(1000),
            150,
            |after, before, size| {
                calls.push((after, before, size));
                // Newest first, as Discord returns a backward page.
                let page = if calls.len() == 1 {
                    Ok(messages((900..1000).rev()))
                } else {
                    Err(anyhow!("503"))
                };
                async move { page }
            },
            |page| {
                stored.extend(page.iter().map(|m| m.msg_id.clone()));
                Ok(())
            },
        )
        .await;
        assert!(result.is_err(), "the failure reaches the caller");
        assert_eq!(
            calls,
            [(None, Some(1000), 100), (None, Some(900), 50)],
            "the second page continues below the first"
        );
        assert_eq!(stored.len(), 100, "the first page is kept");
        assert_eq!(stored[0], "900", "pages are stored oldest first");
    }

    #[tokio::test]
    async fn a_forward_walk_reports_the_limit_and_no_history_cursor() {
        let mut calls = Vec::new();
        let page = paginate(
            Some(10),
            Some(5),
            150,
            |after, before, size| {
                calls.push((after, before, size));
                let start = after.unwrap_or(0) + 1;
                let page = messages(start..start + u64::from(size));
                async move { Ok(page) }
            },
            |_| Ok(()),
        )
        .await
        .unwrap();
        assert_eq!(
            calls,
            [(Some(10), None, 100), (Some(110), None, 50)],
            "`before` is left out when walking forward"
        );
        assert!(page.hit_limit, "both pages were full");
        assert_eq!(page.messages.len(), 150);
        assert_eq!(page.oldest_msg_id, None, "only a backward walk moves it");
    }
}
