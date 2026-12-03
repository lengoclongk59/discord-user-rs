//! In-memory event-driven cache for Discord objects.
//!
//! The cache is updated from gateway events *before* listeners are notified,
//! matching serenity's `update_cache_with_event()` ordering guarantee.
//!
//! # Supported caches
//! - [`Cache::guild`] / [`Cache::guilds`] — keyed by guild ID string
//! - [`Cache::user`]  / [`Cache::users`]  — keyed by user ID string
//! - [`Cache::message`] / [`Cache::channel_messages`] — per-channel LRU ring
//!
//! # Usage
//! ```no_run
//! # fn example(user: &discord_user::DiscordUser) {
//! // Cache is populated automatically after init():
//! if let Some(guild) = user.cache().guild("123456789") {
//!     println!("Guild: {:?}", guild.name);
//! }
//! if let Some(msg) = user.cache().message("channel_id", "message_id") {
//!     println!("Cached message: {}", msg.content);
//! }
//! # }
//! ```

use std::{
    collections::{HashSet, VecDeque},
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use dashmap::DashMap;
use serde_json::Value;
use tracing::warn;

use crate::types::{Channel, Guild, Message, Role, User};

/// Default maximum number of messages kept per channel.
pub const DEFAULT_MAX_MESSAGES: usize = 100;

/// Controls which objects are cached and how large each cache may grow.
///
/// Pass to [`Cache::with_settings`] or [`DiscordUserBuilder::cache_settings`].
///
/// # Example
/// ```
/// use std::time::Duration;
///
/// use discord_user::cache::CacheSettings;
/// let settings = CacheSettings {
///     cache_guilds: true,
///     cache_users: true,
///     cache_messages: true,
///     max_messages: 50,
///     time_to_live: Some(Duration::from_secs(3600)),
/// };
/// ```
#[derive(Debug, Clone)]
pub struct CacheSettings {
    /// Cache guilds, with their channels and roles, populated from READY and
    /// GUILD_CREATE/UPDATE/DELETE events. DM channels are cached either way.
    pub cache_guilds: bool,
    /// Cache users from message authors and guild members. Users are never
    /// tied to a guild, so without `time_to_live` every user seen stays.
    pub cache_users: bool,
    /// Cache messages per-channel with LRU eviction. A channel's messages
    /// are dropped with the channel (CHANNEL_DELETE, THREAD_DELETE, leaving
    /// its guild). A thread that is archived, or that a THREAD_LIST_SYNC no
    /// longer lists, keeps its messages until then: every thread the
    /// session saw a message in holds up to `max_messages`.
    pub cache_messages: bool,
    /// Maximum messages stored per channel.  0 disables message caching
    /// regardless of `cache_messages`.
    pub max_messages: usize,
    /// Optional TTL for guild and user cache entries.  An expired entry is
    /// evicted when it is read or listed, and writes to the cache sweep out
    /// every expired entry at most once per TTL.
    /// `None` (the default) means entries never expire.
    pub time_to_live: Option<Duration>,
}

impl Default for CacheSettings {
    fn default() -> Self {
        Self {
            cache_guilds: true,
            cache_users: true,
            cache_messages: true,
            max_messages: DEFAULT_MAX_MESSAGES,
            time_to_live: None,
        }
    }
}

/// Per-channel message ring — a `VecDeque` of messages capped at
/// `max_messages`. The front is the oldest; the back is the newest.
struct MessageRing {
    messages: VecDeque<Message>,
    max: usize,
}

impl MessageRing {
    fn new(max: usize) -> Self {
        Self {
            messages: VecDeque::with_capacity(max.min(128)),
            max,
        }
    }

    fn push(&mut self, msg: Message) {
        // Update existing message (edit) if ID already present
        if let Some(pos) = self.messages.iter().position(|m| m.id == msg.id) {
            self.messages[pos] = msg;
            return;
        }
        if self.max == 0 {
            return;
        }
        if self.messages.len() >= self.max {
            self.messages.pop_front(); // evict oldest
        }
        self.messages.push_back(msg);
    }

    fn remove(&mut self, message_id: &str) -> Option<Message> {
        if let Some(pos) = self.messages.iter().position(|m| m.id == message_id) {
            return self.messages.remove(pos);
        }
        None
    }

    fn get(&self, message_id: &str) -> Option<&Message> {
        self.messages.iter().find(|m| m.id == message_id)
    }

    fn all(&self) -> Vec<Message> {
        self.messages.iter().cloned().collect()
    }
}

/// A guild or user with the time it was stored. One map entry holds both, so
/// TTL eviction checks and removes it in one step.
struct Timed<T> {
    value: T,
    stored_at: Instant,
}

impl<T> Timed<T> {
    fn new(value: T) -> Self {
        Self {
            value,
            stored_at: Instant::now(),
        }
    }
}

/// A cached role and its guild. A role does not name its guild, and the
/// guild entry may have expired, so a guild's roles are found by this id.
struct GuildRole {
    guild_id: String,
    role: Role,
}

/// Shared, thread-safe in-memory cache.
///
/// Clone is cheap — all fields are `Arc`-backed.
#[derive(Clone)]
pub struct Cache {
    /// Active settings controlling what is cached.
    settings: CacheSettings,
    /// Guild objects keyed by guild ID string.
    /// Populated on READY (user sessions) and GUILD_CREATE, updated on
    /// GUILD_UPDATE, removed on GUILD_DELETE.
    guilds: Arc<DashMap<String, Timed<Guild>>>,
    /// User objects keyed by user ID string.
    /// Populated from message authors, guild member data, and USER_UPDATE
    /// events.
    users: Arc<DashMap<String, Timed<User>>>,
    /// When writes last swept expired guilds and users (TTL only).
    last_sweep: Arc<Mutex<Instant>>,
    /// Per-channel message ring-buffers.
    /// Key = channel_id string.  Each ring holds at most `max_messages`
    /// messages.
    messages: Arc<DashMap<String, MessageRing>>,
    /// Channel objects keyed by channel ID string.
    /// Populated on READY and GUILD_CREATE (from guild channels),
    /// CHANNEL_CREATE/UPDATE/DELETE.
    channels: Arc<DashMap<String, Channel>>,
    /// Role objects, with their guild, keyed by role ID string.
    /// Populated on READY and GUILD_CREATE (from guild roles),
    /// GUILD_ROLE_CREATE/UPDATE/DELETE.
    roles: Arc<DashMap<String, GuildRole>>,
}

impl Default for Cache {
    fn default() -> Self {
        Self::with_settings(CacheSettings::default())
    }
}

impl Cache {
    /// Create a cache with default settings.
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a cache governed by the given `CacheSettings`.
    pub fn with_settings(settings: CacheSettings) -> Self {
        Self {
            settings,
            guilds: Arc::new(DashMap::new()),
            users: Arc::new(DashMap::new()),
            last_sweep: Arc::new(Mutex::new(Instant::now())),
            messages: Arc::new(DashMap::new()),
            channels: Arc::new(DashMap::new()),
            roles: Arc::new(DashMap::new()),
        }
    }

    /// Create a cache that keeps at most `max_messages` messages per channel.
    /// Pass `0` to disable message caching entirely.
    pub fn with_max_messages(max_messages: usize) -> Self {
        Self::with_settings(CacheSettings {
            max_messages,
            ..CacheSettings::default()
        })
    }

    /// Return a reference to the active cache settings.
    pub fn settings(&self) -> &CacheSettings {
        &self.settings
    }

    // ── Guild ───────────────────────────────────────────────────────────────

    /// Look up a guild by its ID string.
    ///
    /// Returns `None` if the entry does not exist or has exceeded its TTL
    /// (lazily evicted on access when `CacheSettings::time_to_live` is set).
    pub fn guild(&self, guild_id: &str) -> Option<Guild> {
        self.fresh(&self.guilds, guild_id)
    }

    /// Return an iterator over all cached guilds (excluding any TTL-expired
    /// entries).
    ///
    /// Each item is a clone of the stored `Guild`; the cache is not locked for
    /// the duration of the iteration.
    pub fn guilds(&self) -> Vec<Guild> {
        self.evict_expired(&self.guilds);
        self.guilds.iter().map(|r| r.value.clone()).collect()
    }

    /// Number of guilds currently in the cache (including any not-yet-evicted
    /// expired entries).
    pub fn guild_count(&self) -> usize {
        self.guilds.len()
    }

    // ── User ────────────────────────────────────────────────────────────────

    /// Look up a user by their ID string.
    ///
    /// Returns `None` if the entry does not exist or has exceeded its TTL
    /// (lazily evicted on access when `CacheSettings::time_to_live` is set).
    pub fn user(&self, user_id: &str) -> Option<User> {
        self.fresh(&self.users, user_id)
    }

    /// Return all cached users (excluding any TTL-expired entries).
    pub fn users(&self) -> Vec<User> {
        self.evict_expired(&self.users);
        self.users.iter().map(|r| r.value.clone()).collect()
    }

    /// Number of users currently in the cache (including any not-yet-evicted
    /// expired entries).
    pub fn user_count(&self) -> usize {
        self.users.len()
    }

    // ── Message ─────────────────────────────────────────────────────────────

    /// Look up a specific message by channel and message ID.
    pub fn message(&self, channel_id: &str, message_id: &str) -> Option<Message> {
        self.messages.get(channel_id)?.get(message_id).cloned()
    }

    /// Return all cached messages for a channel, oldest first.
    pub fn channel_messages(&self, channel_id: &str) -> Vec<Message> {
        self.messages
            .get(channel_id)
            .map(|r| r.all())
            .unwrap_or_default()
    }

    /// Total number of cached messages across all channels.
    pub fn message_count(&self) -> usize {
        self.messages.iter().map(|r| r.messages.len()).sum()
    }

    // ── Channel ─────────────────────────────────────────────────────────────

    /// Look up a channel by its ID string.
    pub fn channel(&self, channel_id: &str) -> Option<Channel> {
        self.channels.get(channel_id).map(|c| c.clone())
    }

    /// Return all cached channels.
    pub fn channels(&self) -> Vec<Channel> {
        self.channels.iter().map(|r| r.value().clone()).collect()
    }

    /// Number of channels currently in the cache.
    pub fn channel_count(&self) -> usize {
        self.channels.len()
    }

    // ── Role ────────────────────────────────────────────────────────────────

    /// Look up a role by its ID string.
    pub fn role(&self, role_id: &str) -> Option<Role> {
        self.roles.get(role_id).map(|r| r.role.clone())
    }

    /// Return all cached roles.
    pub fn roles(&self) -> Vec<Role> {
        self.roles.iter().map(|r| r.role.clone()).collect()
    }

    /// Number of roles currently in the cache.
    pub fn role_count(&self) -> usize {
        self.roles.len()
    }

    // ── Internal mutators (called by event processing) ───────────────────────

    /// Insert or replace a guild in the cache.  No-op if `cache_guilds` is
    /// false.
    pub(crate) fn upsert_guild(&self, guild: Guild) {
        if self.settings.cache_guilds {
            self.sweep_if_due();
            self.guilds.insert(guild.id.clone(), Timed::new(guild));
        }
    }

    /// Remove a guild, with its channels, roles and their messages, from the
    /// cache.  Returns the removed guild if present.
    pub(crate) fn remove_guild(&self, guild_id: &str) -> Option<Guild> {
        self.remove_guild_channels(guild_id, |_| false);
        // Threads are not cached as channels; their messages name the guild.
        self.messages.retain(|_, ring| {
            ring.messages
                .front()
                .is_none_or(|m| m.guild_id.as_deref() != Some(guild_id))
        });
        // By guild id: a guild the TTL evicted is gone, its roles are not.
        self.roles.retain(|_, r| r.guild_id != guild_id);
        self.guilds.remove(guild_id).map(|(_, guild)| guild.value)
    }

    /// Insert or replace a user in the cache.  No-op if `cache_users` is false.
    pub(crate) fn upsert_user(&self, user: User) {
        if self.settings.cache_users {
            self.sweep_if_due();
            self.users.insert(user.id.clone(), Timed::new(user));
        }
    }

    /// Insert or update a message in the per-channel ring.
    /// No-op if `cache_messages` is false or `max_messages == 0`.
    pub(crate) fn upsert_message(&self, msg: Message) {
        if !self.settings.cache_messages || self.settings.max_messages == 0 {
            return;
        }
        let max = self.settings.max_messages;
        self.messages
            .entry(msg.channel_id.clone())
            .or_insert_with(|| MessageRing::new(max))
            .push(msg);
    }

    /// Remove a message from its channel ring.
    pub(crate) fn remove_message(&self, channel_id: &str, message_id: &str) -> Option<Message> {
        self.messages.get_mut(channel_id)?.remove(message_id)
    }

    /// Insert or replace a channel in the cache.  A guild channel is skipped
    /// if `cache_guilds` is false.
    pub(crate) fn upsert_channel(&self, channel: Channel) {
        if self.settings.cache_guilds || channel.guild_id.is_none() {
            self.channels.insert(channel.id.clone(), channel);
        }
    }

    /// Remove a channel from the cache. Returns the removed channel if present.
    pub(crate) fn remove_channel(&self, channel_id: &str) -> Option<Channel> {
        self.channels.remove(channel_id).map(|(_, c)| c)
    }

    /// Insert or replace a role of `guild_id` in the cache.  No-op if
    /// `cache_guilds` is false.
    pub(crate) fn upsert_role(&self, guild_id: &str, role: Role) {
        if self.settings.cache_guilds {
            let guild_id = guild_id.to_string();
            self.roles
                .insert(role.id.clone(), GuildRole { guild_id, role });
        }
    }

    /// Remove a role from the cache. Returns the removed role if present.
    pub(crate) fn remove_role(&self, role_id: &str) -> Option<Role> {
        self.roles.remove(role_id).map(|(_, r)| r.role)
    }

    // ── Gateway event updates (payloads already normalized) ─────────────────

    /// Cache what a READY payload carries: a user session's guilds and the
    /// deduplicated `users` (DEDUPE_USER_OBJECTS capability).
    ///
    /// A bot's READY lists only unavailable guild stubs, which are skipped;
    /// its guilds arrive later through GUILD_CREATE. READY starts a new
    /// session and lists all of its guilds, so cached guilds it does not
    /// list are gone.
    pub(crate) fn update_from_ready(&self, ready: &Value) {
        if let Some(guilds) = ready["guilds"].as_array() {
            let listed: HashSet<&str> = guilds.iter().filter_map(|g| g["id"].as_str()).collect();
            let mut gone: HashSet<String> = self.guilds.iter().map(|g| g.key().clone()).collect();
            // A guild the TTL evicted still has its roles cached.
            gone.extend(self.roles.iter().map(|r| r.guild_id.clone()));
            gone.retain(|id| !listed.contains(id.as_str()));
            for id in gone {
                self.remove_guild(&id);
            }
            for guild in guilds {
                self.upsert_gateway_guild(guild);
            }
        }
        if let Some(users) = ready["users"].as_array() {
            for user in users {
                if let Ok(user) = serde_json::from_value::<User>(user.clone()) {
                    self.upsert_user(user);
                }
            }
        }
    }

    /// Cache a gateway guild (from READY or GUILD_CREATE) with its channels
    /// and roles. An unavailable guild carries nothing to cache.
    pub(crate) fn upsert_gateway_guild(&self, payload: &Value) {
        if payload["unavailable"] != true {
            self.store_guild(payload.clone(), payload);
        }
    }

    /// Apply a GUILD_DELETE. A guild in an outage (`unavailable: true`) stays
    /// cached until its GUILD_CREATE; otherwise the user left it.
    pub(crate) fn delete_gateway_guild(&self, payload: &Value) {
        if payload["unavailable"] != true {
            if let Some(id) = payload["id"].as_str() {
                self.remove_guild(id);
            }
        }
    }

    /// Apply a GUILD_UPDATE payload over the cached guild.
    ///
    /// GUILD_UPDATE carries a plain guild object, without gateway-only fields
    /// such as `channels`, `joined_at` or `member_count`, so every key the
    /// payload lacks keeps its cached value. With no cached guild to
    /// complete, only the payload's roles are cached.
    pub(crate) fn update_guild(&self, payload: &Value) {
        let cached = payload["id"]
            .as_str()
            .and_then(|id| self.guild(id))
            .and_then(|guild| serde_json::to_value(guild).ok());
        match (cached, payload.as_object()) {
            (Some(Value::Object(mut fields)), Some(update)) => {
                fields.extend(update.clone());
                self.store_guild(Value::Object(fields), payload);
            }
            _ => {
                let roles = serde_json::from_value::<Vec<Role>>(payload["roles"].clone());
                if let (Some(id), Ok(roles)) = (payload["id"].as_str(), roles) {
                    self.replace_guild_roles(id, &roles);
                }
            }
        }
    }

    /// Cache a channel from CHANNEL_CREATE or CHANNEL_UPDATE, also in its
    /// cached guild's `channels` list.
    pub(crate) fn update_channel(&self, channel: Channel) {
        let guild_id = channel.guild_id.as_deref();
        if let Some(mut guild) = guild_id.and_then(|id| self.guilds.get_mut(id)) {
            let channels = &mut guild.value.channels;
            match channels.iter_mut().find(|c| c.id == channel.id) {
                Some(slot) => *slot = channel.clone(),
                None => channels.push(channel.clone()),
            }
        }
        self.upsert_channel(channel);
    }

    /// Remove a channel or thread on CHANNEL_DELETE or THREAD_DELETE, with
    /// its messages, also from its cached guild's `channels` list.
    pub(crate) fn delete_channel(&self, guild_id: Option<&str>, channel_id: &str) {
        if let Some(mut guild) = guild_id.and_then(|id| self.guilds.get_mut(id)) {
            guild.value.channels.retain(|c| c.id != channel_id);
        }
        self.remove_channel(channel_id);
        self.messages.remove(channel_id);
    }

    /// Cache a role from GUILD_ROLE_CREATE or GUILD_ROLE_UPDATE, also in its
    /// cached guild's `roles` list.
    pub(crate) fn update_guild_role(&self, guild_id: Option<&str>, role: Role) {
        // Without its guild, nothing would ever remove it.
        let Some(guild_id) = guild_id else {
            return;
        };
        if let Some(mut guild) = self.guilds.get_mut(guild_id) {
            let roles = &mut guild.value.roles;
            match roles.iter_mut().find(|r| r.id == role.id) {
                Some(slot) => *slot = role.clone(),
                None => roles.push(role.clone()),
            }
        }
        self.upsert_role(guild_id, role);
    }

    /// Remove a role on GUILD_ROLE_DELETE, also from its cached guild's
    /// `roles` list.
    pub(crate) fn delete_guild_role(&self, guild_id: Option<&str>, role_id: &str) {
        if let Some(mut guild) = guild_id.and_then(|id| self.guilds.get_mut(id)) {
            guild.value.roles.retain(|r| r.id != role_id);
        }
        self.remove_role(role_id);
    }

    /// Cache `guild`, and the channels and roles `payload` itself carries.
    ///
    /// Lists `guild` keeps from the cached guild are already in the per-id
    /// channel and role caches, which may hold newer entries.
    fn store_guild(&self, guild: Value, payload: &Value) {
        let guild: Guild = match serde_json::from_value(guild) {
            Ok(guild) => guild,
            Err(e) => {
                warn!(guild_id = ?payload["id"].as_str(), error = %e, "Failed to cache guild");
                return;
            }
        };
        // A payload's channel or role list is the guild's whole list, so a
        // cached entry it lacks was deleted, e.g. while the session was down.
        if payload.get("channels").is_some() {
            let listed: HashSet<&str> = guild.channels.iter().map(|c| c.id.as_str()).collect();
            self.remove_guild_channels(&guild.id, |id| listed.contains(id));
            for channel in &guild.channels {
                self.upsert_channel(channel.clone());
            }
        }
        if payload.get("roles").is_some() {
            self.replace_guild_roles(&guild.id, &guild.roles);
        }
        self.upsert_guild(guild);
    }

    /// Cache `roles` as the whole role list of `guild_id`, dropping its
    /// cached roles that `roles` lacks.
    fn replace_guild_roles(&self, guild_id: &str, roles: &[Role]) {
        let listed: HashSet<&str> = roles.iter().map(|r| r.id.as_str()).collect();
        self.roles
            .retain(|id, r| r.guild_id != guild_id || listed.contains(id.as_str()));
        for role in roles {
            self.upsert_role(guild_id, role.clone());
        }
    }

    /// Remove the cached channels of `guild_id` for which `keep` is false,
    /// with their messages.
    fn remove_guild_channels(&self, guild_id: &str, keep: impl Fn(&str) -> bool) {
        self.channels.retain(|id, channel| {
            let drop = channel.guild_id.as_deref() == Some(guild_id) && !keep(id);
            if drop {
                self.messages.remove(id);
            }
            !drop
        });
    }

    /// Returns the entry at `key` unless it has outlived the TTL, in which
    /// case it is evicted. Checked and removed in one step, so an entry
    /// stored meanwhile is never the one removed.
    fn fresh<T: Clone>(&self, map: &DashMap<String, Timed<T>>, key: &str) -> Option<T> {
        if let Some(ttl) = self.settings.time_to_live {
            if map
                .remove_if(key, |_, entry| entry.stored_at.elapsed() > ttl)
                .is_some()
            {
                return None;
            }
        }
        map.get(key).map(|entry| entry.value.clone())
    }

    /// Evicts every entry of `map` that has outlived the TTL.
    fn evict_expired<T>(&self, map: &DashMap<String, Timed<T>>) {
        if let Some(ttl) = self.settings.time_to_live {
            map.retain(|_, entry| entry.stored_at.elapsed() <= ttl);
        }
    }

    /// Evicts expired guilds and users if a TTL has passed since the last
    /// sweep, so entries nobody reads again do not stay forever.
    fn sweep_if_due(&self) {
        let Some(ttl) = self.settings.time_to_live else {
            return;
        };
        // Busy means another writer is sweeping right now.
        let Ok(mut last_sweep) = self.last_sweep.try_lock() else {
            return;
        };
        if last_sweep.elapsed() < ttl {
            return;
        }
        *last_sweep = Instant::now();
        drop(last_sweep);
        self.evict_expired(&self.guilds);
        self.evict_expired(&self.users);
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::Guild;

    fn make_guild(id: &str, name: &str) -> Guild {
        Guild {
            id: id.to_string(),
            name: Some(name.to_string()),
            ..Default::default()
        }
    }

    #[test]
    fn upsert_and_get_guild() {
        let cache = Cache::new();
        cache.upsert_guild(make_guild("111", "Test Guild"));
        let g = cache.guild("111").expect("guild should be cached");
        assert_eq!(g.name.as_deref(), Some("Test Guild"));
    }

    #[test]
    fn update_guild_replaces_entry() {
        let cache = Cache::new();
        cache.upsert_guild(make_guild("222", "Old Name"));
        cache.upsert_guild(make_guild("222", "New Name"));
        assert_eq!(
            cache.guild("222").unwrap().name.as_deref(),
            Some("New Name")
        );
        assert_eq!(cache.guild_count(), 1);
    }

    #[test]
    fn remove_guild() {
        let cache = Cache::new();
        cache.upsert_guild(make_guild("333", "To Remove"));
        assert!(cache.remove_guild("333").is_some());
        assert!(cache.guild("333").is_none());
    }

    #[test]
    fn guilds_list_returns_all() {
        let cache = Cache::new();
        cache.upsert_guild(make_guild("1", "A"));
        cache.upsert_guild(make_guild("2", "B"));
        assert_eq!(cache.guild_count(), 2);
        assert_eq!(cache.guilds().len(), 2);
    }

    fn make_user(id: &str, name: &str) -> User {
        serde_json::from_value(serde_json::json!({
            "id": id,
            "username": name,
            "discriminator": "0000",
            "avatar": null
        }))
        .unwrap()
    }

    #[test]
    fn upsert_and_get_user() {
        let cache = Cache::new();
        cache.upsert_user(make_user("u1", "Alice"));
        let u = cache.user("u1").expect("user should be cached");
        assert_eq!(u.username, "Alice");
    }

    #[test]
    fn update_user_replaces_entry() {
        let cache = Cache::new();
        cache.upsert_user(make_user("u2", "Bob"));
        cache.upsert_user(make_user("u2", "Bobby"));
        assert_eq!(cache.user("u2").unwrap().username, "Bobby");
        assert_eq!(cache.user_count(), 1);
    }

    fn make_msg(channel_id: &str, message_id: &str, content: &str) -> Message {
        serde_json::from_value(serde_json::json!({
            "id": message_id,
            "channel_id": channel_id,
            "author": { "id": "1", "username": "u", "discriminator": "0", "avatar": null },
            "content": content,
            "timestamp": "2024-01-01T00:00:00Z",
            "tts": false,
            "mention_everyone": false,
            "mentions": [],
            "mention_roles": [],
            "attachments": [],
            "embeds": [],
            "pinned": false,
            "type": 0
        }))
        .unwrap()
    }

    #[test]
    fn message_cache_stores_and_retrieves() {
        let cache = Cache::new();
        cache.upsert_message(make_msg("ch1", "m1", "hello"));
        let msg = cache
            .message("ch1", "m1")
            .expect("message should be cached");
        assert_eq!(msg.content, "hello");
    }

    #[test]
    fn message_cache_lru_eviction() {
        // Ring of size 3 — 4th push evicts oldest
        let cache = Cache::with_max_messages(3);
        cache.upsert_message(make_msg("ch2", "1", "first"));
        cache.upsert_message(make_msg("ch2", "2", "second"));
        cache.upsert_message(make_msg("ch2", "3", "third"));
        cache.upsert_message(make_msg("ch2", "4", "fourth"));
        assert!(
            cache.message("ch2", "1").is_none(),
            "oldest should be evicted"
        );
        assert!(cache.message("ch2", "4").is_some());
        assert_eq!(cache.channel_messages("ch2").len(), 3);
    }

    #[test]
    fn message_cache_delete() {
        let cache = Cache::new();
        cache.upsert_message(make_msg("ch3", "m10", "to delete"));
        assert!(cache.remove_message("ch3", "m10").is_some());
        assert!(cache.message("ch3", "m10").is_none());
    }

    #[test]
    fn message_cache_disabled_when_max_zero() {
        let cache = Cache::with_max_messages(0);
        cache.upsert_message(make_msg("ch4", "m1", "ignored"));
        assert_eq!(cache.message_count(), 0);
    }

    #[test]
    fn settings_cache_guilds_false_skips_upsert() {
        let cache = Cache::with_settings(CacheSettings {
            cache_guilds: false,
            ..CacheSettings::default()
        });
        cache.upsert_guild(make_guild("g1", "Ignored"));
        assert!(cache.guild("g1").is_none());
    }

    #[test]
    fn settings_cache_users_false_skips_upsert() {
        let cache = Cache::with_settings(CacheSettings {
            cache_users: false,
            ..CacheSettings::default()
        });
        cache.upsert_user(make_user("u99", "Ghost"));
        assert!(cache.user("u99").is_none());
    }

    #[test]
    fn settings_cache_messages_false_skips_upsert() {
        let cache = Cache::with_settings(CacheSettings {
            cache_messages: false,
            ..CacheSettings::default()
        });
        cache.upsert_message(make_msg("ch5", "m1", "ignored"));
        assert_eq!(cache.message_count(), 0);
    }

    #[test]
    fn settings_accessor_returns_config() {
        let settings = CacheSettings {
            max_messages: 42,
            cache_guilds: false,
            ..CacheSettings::default()
        };
        let cache = Cache::with_settings(settings.clone());
        assert_eq!(cache.settings().max_messages, 42);
        assert!(!cache.settings().cache_guilds);
    }

    #[test]
    fn ttl_expired_guild_returns_none_on_access() {
        // TTL of 0 ns — everything expires immediately.
        let cache = Cache::with_settings(CacheSettings {
            time_to_live: Some(Duration::from_nanos(0)),
            ..CacheSettings::default()
        });
        cache.upsert_guild(make_guild("ttl1", "Expiring"));
        // Sleep 1 ms to guarantee elapsed > 0 ns
        std::thread::sleep(Duration::from_millis(1));
        assert!(cache.guild("ttl1").is_none(), "entry should have expired");
    }

    #[test]
    fn ttl_expired_user_returns_none_on_access() {
        let cache = Cache::with_settings(CacheSettings {
            time_to_live: Some(Duration::from_nanos(0)),
            ..CacheSettings::default()
        });
        cache.upsert_user(make_user("uttl1", "Expiring"));
        std::thread::sleep(Duration::from_millis(1));
        assert!(
            cache.user("uttl1").is_none(),
            "user entry should have expired"
        );
    }

    #[test]
    fn bot_ready_caches_guilds_only_from_guild_create() {
        let cache = Cache::new();
        cache.update_from_ready(&serde_json::json!({
            "user": { "id": "9", "username": "bot", "bot": true },
            "guilds": [{ "id": "g1", "unavailable": true }]
        }));
        assert_eq!(cache.guild_count(), 0, "an unavailable stub is not a guild");

        cache.upsert_gateway_guild(&serde_json::json!({
            "id": "g1",
            "name": "Guild",
            "owner_id": "7",
            "channels": [{ "id": "c1", "type": 0, "guild_id": "g1" }],
            "roles": [{ "id": "g1", "name": "@everyone", "permissions": "1024" }]
        }));
        let guild = cache.guild("g1").expect("GUILD_CREATE caches the guild");
        assert_eq!(guild.name.as_deref(), Some("Guild"));
        assert_eq!(guild.owner_id.as_deref(), Some("7"));
        assert!(cache.channel("c1").is_some());
        assert!(cache.role("g1").is_some());
    }

    #[test]
    fn unavailable_guild_create_is_not_cached() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&serde_json::json!({ "id": "g1", "unavailable": true }));
        assert!(cache.guild("g1").is_none());
    }

    #[test]
    fn ready_caches_deduplicated_users() {
        let cache = Cache::new();
        cache.update_from_ready(&serde_json::json!({
            "guilds": [],
            "users": [{ "id": "u1", "username": "alice", "discriminator": "0" }]
        }));
        assert_eq!(
            cache.user("u1").map(|u| u.username).as_deref(),
            Some("alice")
        );
    }

    #[test]
    fn guild_update_keeps_fields_the_payload_lacks() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&serde_json::json!({
            "id": "g1",
            "name": "Old",
            "joined_at": "2024-01-01T00:00:00+00:00",
            "member_count": 42,
            "large": true,
            "lazy": true,
            "channels": [{
                "id": "c1",
                "type": 0,
                "guild_id": "g1",
                "permission_overwrites": [{ "id": "g1", "type": 0, "allow": "0", "deny": "1024" }]
            }],
            "roles": [{ "id": "g1", "name": "@everyone", "colors": { "primary_color": 1 } }],
            "emojis": [{ "id": "e1", "name": "smile", "user": { "id": "u1", "username": "a" } }],
            "stickers": [{ "id": "s1", "name": "wave", "type": 2, "format_type": 1 }]
        }));
        // A newer CHANNEL_UPDATE must survive a GUILD_UPDATE without channels.
        cache.upsert_channel(Channel {
            id: "c1".into(),
            name: Some("renamed".into()),
            ..Default::default()
        });

        cache.update_guild(&serde_json::json!({
            "id": "g1",
            "name": "New",
            "roles": [{ "id": "g1", "name": "@everyone", "permissions": "8" }]
        }));

        let guild = cache.guild("g1").expect("the guild stays cached");
        assert_eq!(guild.name.as_deref(), Some("New"));
        assert_eq!(guild.channels.len(), 1, "GUILD_UPDATE carries no channels");
        assert_eq!(guild.channels[0].permission_overwrites.len(), 1);
        assert_eq!(
            guild.joined_at.as_deref(),
            Some("2024-01-01T00:00:00+00:00")
        );
        assert_eq!(guild.member_count, Some(42));
        assert!(guild.large && guild.lazy);
        assert_eq!(guild.emojis.len(), 1);
        assert_eq!(guild.stickers.len(), 1);
        assert_eq!(guild.roles[0].permissions, "8", "roles in the payload win");
        assert_eq!(
            cache.role("g1").map(|r| r.permissions).as_deref(),
            Some("8")
        );
        assert_eq!(
            cache.channel("c1").and_then(|c| c.name).as_deref(),
            Some("renamed"),
            "the channel cache is only written from channels the payload carries"
        );
    }

    #[test]
    fn guild_update_for_an_unknown_guild_caches_only_its_roles() {
        let cache = Cache::new();
        cache.update_guild(&serde_json::json!({
            "id": "g2",
            "name": "Fresh",
            "roles": [{ "id": "g2", "name": "@everyone", "permissions": "8" }]
        }));
        assert!(
            cache.guild("g2").is_none(),
            "a GUILD_UPDATE alone would cache a guild without channels or joined_at"
        );
        assert_eq!(
            cache.role("g2").map(|r| r.permissions).as_deref(),
            Some("8")
        );
    }

    /// A gateway guild `id` with one channel `c-<id>` and its @everyone role.
    fn gateway_guild(id: &str) -> serde_json::Value {
        serde_json::json!({
            "id": id,
            "name": id,
            "channels": [{ "id": format!("c-{id}"), "type": 0, "guild_id": id }],
            "roles": [{ "id": id, "name": "@everyone", "permissions": "0" }]
        })
    }

    #[test]
    fn guild_delete_drops_a_left_guild_with_its_channels_and_roles() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&gateway_guild("g1"));
        cache.upsert_gateway_guild(&gateway_guild("g2"));

        cache.delete_gateway_guild(&serde_json::json!({ "id": "g1", "unavailable": true }));
        assert!(
            cache.guild("g1").is_some(),
            "an outage keeps the guild until its GUILD_CREATE"
        );

        cache.delete_gateway_guild(&serde_json::json!({ "id": "g1" }));
        assert!(cache.guild("g1").is_none());
        assert!(cache.channel("c-g1").is_none());
        assert!(cache.role("g1").is_none());
        assert!(
            cache.channel("c-g2").is_some(),
            "other guilds are untouched"
        );
        assert!(cache.role("g2").is_some());
    }

    #[test]
    fn a_fresh_ready_evicts_guilds_it_no_longer_lists() {
        let cache = Cache::new();
        cache.update_from_ready(&serde_json::json!({
            "guilds": [gateway_guild("g1"), gateway_guild("g2")]
        }));
        // A new session after the user was removed from g2 while offline.
        cache.update_from_ready(&serde_json::json!({ "guilds": [gateway_guild("g1")] }));
        assert!(cache.guild("g1").is_some());
        assert!(cache.guild("g2").is_none());
        assert!(cache.channel("c-g2").is_none());
        assert!(cache.role("g2").is_none());
    }

    #[test]
    fn a_fresh_guild_payload_drops_channels_and_roles_it_no_longer_lists() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&serde_json::json!({
            "id": "g1",
            "channels": [
                { "id": "c1", "type": 0, "guild_id": "g1" },
                { "id": "c2", "type": 0, "guild_id": "g1" }
            ],
            "roles": [{ "id": "g1", "name": "@everyone" }, { "id": "r1", "name": "mod" }]
        }));
        cache.upsert_gateway_guild(&gateway_guild("g2"));
        // A new session after c2 and r1 were deleted while it was down.
        cache.update_from_ready(&serde_json::json!({
            "guilds": [
                {
                    "id": "g1",
                    "channels": [{ "id": "c1", "type": 0, "guild_id": "g1" }],
                    "roles": [{ "id": "g1", "name": "@everyone" }]
                },
                gateway_guild("g2")
            ]
        }));
        assert!(cache.channel("c1").is_some());
        assert!(cache.channel("c2").is_none(), "c2 was deleted");
        assert!(cache.role("g1").is_some());
        assert!(cache.role("r1").is_none(), "r1 was deleted");
        assert!(
            cache.channel("c-g2").is_some(),
            "other guilds are untouched"
        );
    }

    #[test]
    fn an_expired_guild_still_takes_its_roles_with_it() {
        let ttl = Duration::from_millis(5);
        let cache = Cache::with_settings(CacheSettings {
            time_to_live: Some(ttl),
            ..CacheSettings::default()
        });
        let expire = |id: &str| {
            std::thread::sleep(ttl * 2);
            assert!(cache.guild(id).is_none(), "{id} outlived its TTL");
        };
        let with_mod = serde_json::json!({
            "id": "g1",
            "roles": [{ "id": "g1", "name": "@everyone" }, { "id": "r1", "name": "mod" }]
        });

        cache.upsert_gateway_guild(&with_mod);
        expire("g1");
        // A new session after r1 was deleted while it was down.
        cache.upsert_gateway_guild(&gateway_guild("g1"));
        assert!(cache.role("r1").is_none(), "r1 was deleted");

        expire("g1");
        cache.update_guild(&with_mod);
        assert!(cache.role("r1").is_some(), "GUILD_UPDATE caches its roles");
        cache.delete_gateway_guild(&serde_json::json!({ "id": "g1" }));
        assert_eq!(cache.role_count(), 0, "leaving g1 drops its roles");

        cache.upsert_gateway_guild(&gateway_guild("g2"));
        expire("g2");
        cache.update_from_ready(&serde_json::json!({ "guilds": [] }));
        assert_eq!(cache.role_count(), 0, "a READY without g2 drops its roles");
    }

    #[test]
    fn channel_and_role_events_keep_the_guild_lists_current() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&gateway_guild("g1"));

        let role: Role = serde_json::from_value(
            serde_json::json!({ "id": "g1", "name": "@everyone", "permissions": "8" }),
        )
        .expect("role parses");
        cache.update_guild_role(Some("g1"), role);
        let added: Role = serde_json::from_value(serde_json::json!({ "id": "r1", "name": "mod" }))
            .expect("role parses");
        cache.update_guild_role(Some("g1"), added);
        cache.delete_guild_role(Some("g1"), "r1");
        let roles = cache.guild("g1").expect("guild cached").roles;
        assert_eq!(roles.len(), 1, "r1 was created, then deleted");
        assert_eq!(
            roles[0].permissions, "8",
            "compute_permissions reads the guild's roles"
        );

        cache.update_channel(Channel {
            id: "c2".into(),
            guild_id: Some("g1".into()),
            ..Default::default()
        });
        cache.delete_channel(Some("g1"), "c-g1");
        let channels = cache.guild("g1").expect("guild cached").channels;
        assert_eq!(
            channels.iter().map(|c| c.id.as_str()).collect::<Vec<_>>(),
            ["c2"]
        );
        assert!(cache.channel("c-g1").is_none());
        assert!(cache.channel("c2").is_some());
    }

    #[test]
    fn messages_go_with_their_channel_thread_or_guild() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&serde_json::json!({
            "id": "g1",
            "channels": [
                { "id": "c1", "type": 0, "guild_id": "g1" },
                { "id": "c2", "type": 0, "guild_id": "g1" }
            ]
        }));
        cache.upsert_gateway_guild(&gateway_guild("g2"));
        // t1 is a thread of g1: threads are not cached as channels.
        for (channel, guild) in [("c1", "g1"), ("c2", "g1"), ("t1", "g1"), ("c-g2", "g2")] {
            let mut msg = make_msg(channel, "m1", "hi");
            msg.guild_id = Some(guild.to_string());
            cache.upsert_message(msg);
        }
        cache.upsert_message(make_msg("dm1", "m1", "hi"));

        cache.delete_channel(None, "dm1");
        assert!(cache.message("dm1", "m1").is_none(), "a closed DM");

        // A new session after c2 was deleted while it was down.
        cache.upsert_gateway_guild(&serde_json::json!({
            "id": "g1",
            "channels": [{ "id": "c1", "type": 0, "guild_id": "g1" }]
        }));
        assert!(cache.message("c2", "m1").is_none(), "c2 was deleted");
        assert!(cache.message("c1", "m1").is_some());

        cache.delete_gateway_guild(&serde_json::json!({ "id": "g1" }));
        assert!(cache.message("c1", "m1").is_none());
        assert!(cache.message("t1", "m1").is_none(), "the thread's messages");
        assert!(
            cache.message("c-g2", "m1").is_some(),
            "other guilds are untouched"
        );
        assert_eq!(cache.message_count(), 1);
    }

    #[test]
    fn writes_sweep_out_expired_entries_nobody_reads() {
        let cache = Cache::with_settings(CacheSettings {
            time_to_live: Some(Duration::from_millis(20)),
            ..CacheSettings::default()
        });
        cache.upsert_user(make_user("old", "Old"));
        cache.upsert_guild(make_guild("g-old", "Old"));
        std::thread::sleep(Duration::from_millis(30));

        cache.upsert_user(make_user("new", "New"));
        assert_eq!(
            cache.user_count(),
            1,
            "the write swept out the expired user"
        );
        assert_eq!(cache.guild_count(), 0, "and the expired guild");
        assert!(cache.user("new").is_some());
    }

    #[test]
    fn cache_guilds_false_skips_their_channels_and_roles() {
        let cache = Cache::with_settings(CacheSettings {
            cache_guilds: false,
            ..CacheSettings::default()
        });
        cache.upsert_gateway_guild(&gateway_guild("g1"));
        let role: Role = serde_json::from_value(serde_json::json!({ "id": "r1", "name": "mod" }))
            .expect("role parses");
        cache.update_guild_role(Some("g1"), role);
        cache.update_channel(Channel {
            id: "c2".into(),
            guild_id: Some("g1".into()),
            ..Default::default()
        });
        cache.update_channel(Channel {
            id: "dm1".into(),
            ..Default::default()
        });

        assert!(cache.guild("g1").is_none());
        assert_eq!(cache.role_count(), 0, "roles would outlive the guild");
        assert!(cache.channel("c-g1").is_none());
        assert!(cache.channel("c2").is_none());
        assert!(cache.channel("dm1").is_some(), "a DM belongs to no guild");
    }

    #[test]
    fn no_ttl_entries_stay_indefinitely() {
        let cache = Cache::with_settings(CacheSettings {
            time_to_live: None,
            ..CacheSettings::default()
        });
        cache.upsert_guild(make_guild("perm1", "Permanent"));
        std::thread::sleep(Duration::from_millis(1));
        assert!(
            cache.guild("perm1").is_some(),
            "entry without TTL should persist"
        );
    }
}
