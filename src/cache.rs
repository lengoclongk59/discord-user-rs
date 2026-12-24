//! In-memory event-driven cache for Discord objects.
//!
//! The cache is updated from gateway events *before* listeners are notified,
//! matching serenity's `update_cache_with_event()` ordering guarantee.
//!
//! # Supported caches
//! - [`Cache::guild`] / [`Cache::guilds`] — keyed by guild ID string
//! - [`Cache::user`]  / [`Cache::users`]  — keyed by user ID string
//! - [`Cache::message`] / [`Cache::channel_messages`] — per-channel LRU ring
//! - [`Cache::channel`] / [`Cache::role`] — guild channels, threads and DMs;
//!   guild roles
//! - [`Cache::read_state`] — where the user has read up to, per channel
//! - [`Cache::presence`] — the last presence received, per user
//!
//! # Sessions
//! A RESUME continues the gateway session: Discord replays the events missed
//! while the connection was down, so the cache stays whole. A READY follows
//! an IDENTIFY, which starts a new session, and nothing that happened in
//! between is replayed. The cache then reseeds what READY carries (guilds
//! with their channels, threads and roles, read states, presences), drops
//! every cached message, and bumps [`Cache::epoch`]. A consumer that keeps
//! message history of its own should refetch it when the epoch changes.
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
    collections::{HashMap, HashSet, VecDeque},
    mem,
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc, Mutex,
    },
    time::{Duration, Instant},
};

use dashmap::DashMap;
use serde::Deserialize;
use serde_json::Value;
use tracing::warn;

use crate::typed_events::{MessageAckEvent, PresenceUpdateEvent, ReadState, ReadStateEntry};
use crate::types::{
    Channel, Emoji, Guild, Message, MessageFlags, Reaction, ReactionCountDetails, Role,
    ThreadMember, User,
};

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
    /// Cache messages per-channel with LRU eviction. MESSAGE_CREATE adds a
    /// message; MESSAGE_UPDATE replaces only one already cached. A channel's
    /// messages are dropped with the channel (CHANNEL_DELETE, THREAD_DELETE,
    /// a guild payload or THREAD_LIST_SYNC that no longer lists it, leaving
    /// its guild), and every channel's on a READY (see [`Cache::epoch`]). An
    /// archived thread keeps its messages until then: every thread the
    /// session saw a message in holds up to `max_messages`.
    pub cache_messages: bool,
    /// Maximum messages stored per channel.  0 disables message caching
    /// regardless of `cache_messages`.
    pub max_messages: usize,
    /// Optional TTL for guild, user and presence cache entries.  An expired
    /// entry is evicted when it is read or listed, and writes to the cache
    /// sweep out every expired entry at most once per TTL.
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

    /// Add a created message as the newest, or replace it when it is
    /// already held.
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

    fn get_mut(&mut self, message_id: &str) -> Option<&mut Message> {
        self.messages.iter_mut().find(|m| m.id == message_id)
    }

    fn all(&self) -> Vec<Message> {
        self.messages.iter().cloned().collect()
    }
}

/// A guild, user or presence with the time it was stored. One map entry
/// holds both, so TTL eviction checks and removes it in one step.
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

/// A channel's read state, with the version of the MESSAGE_ACK that last
/// moved it.
struct ChannelReadState {
    entry: ReadStateEntry,
    /// `None` until an ack: READY's read-state version is not compared with
    /// an ack's, so the first ack of a session always applies.
    ack_version: Option<u64>,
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
    /// The number of READYs applied; see [`Cache::epoch`].
    epoch: Arc<AtomicU64>,
    /// The current user's id, from the last READY.
    current_user_id: Arc<Mutex<Option<String>>>,
    /// Read states keyed by channel ID string, from READY and MESSAGE_ACK.
    read_states: Arc<DashMap<String, ChannelReadState>>,
    /// Presences keyed by user ID string, from READY, READY_SUPPLEMENTAL and
    /// PRESENCE_UPDATE.
    presences: Arc<DashMap<String, Timed<PresenceUpdateEvent>>>,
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
            epoch: Arc::new(AtomicU64::new(0)),
            current_user_id: Arc::new(Mutex::new(None)),
            read_states: Arc::new(DashMap::new()),
            presences: Arc::new(DashMap::new()),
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

    // ── Session ─────────────────────────────────────────────────────────────

    /// The session epoch: how many READYs the cache has applied, 0 before
    /// the first.
    ///
    /// A READY follows an IDENTIFY, which starts a new session, and the
    /// events missed since the last one are not replayed: the cache drops its
    /// messages then, and a consumer that keeps message history of its own
    /// should refetch it when the epoch changes. A RESUME replays what was
    /// missed and keeps the epoch.
    pub fn epoch(&self) -> u64 {
        self.epoch.load(Ordering::Acquire)
    }

    /// Where the user has read up to in `channel_id`: the last message read
    /// and the unread mentions (for a DM, unread messages).
    ///
    /// Seeded from READY's `read_state`, which each READY replaces, and moved
    /// by MESSAGE_ACK, a read in any of the user's clients. `None` for a
    /// channel neither named, and for a bot, which has no read state.
    pub fn read_state(&self, channel_id: &str) -> Option<ReadStateEntry> {
        self.read_states.get(channel_id).map(|s| s.entry.clone())
    }

    /// The last presence received for `user_id`, from READY's `presences`,
    /// READY_SUPPLEMENTAL's `merged_presences.friends` or a PRESENCE_UPDATE,
    /// guild or friend, whichever came last.
    ///
    /// READY carries the friends' presences for IDENTIFY capabilities 0, and
    /// READY_SUPPLEMENTAL with the default ones. Each READY replaces them
    /// all. Kept only when `cache_users` is set, and evicted after
    /// `CacheSettings::time_to_live` like a user.
    pub fn presence(&self, user_id: &str) -> Option<PresenceUpdateEvent> {
        self.fresh(&self.presences, user_id)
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
        // A thread the cache never listed still holds messages, which name
        // the guild.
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

    /// Replace a cached message with its MESSAGE_UPDATE, and return the
    /// version it replaced.
    ///
    /// The edit of a message the channel's ring does not hold is not cached:
    /// the ring is in creation order, and an old message would go in as the
    /// newest. `keep_reactions` keeps the cached reactions, for an update
    /// that carries none.
    ///
    /// An update that takes HAS_THREAD off a cached message also drops the
    /// message's thread, like a THREAD_DELETE: Discord clears the flag when
    /// the thread is deleted, and a user session misses most THREAD_DELETEs.
    pub(crate) fn update_message(&self, mut msg: Message, keep_reactions: bool) -> Option<Message> {
        let guild_id = msg.guild_id.clone();
        let (old, unhooked) = {
            let mut ring = self.messages.get_mut(&msg.channel_id)?;
            let cached = ring.get_mut(&msg.id)?;
            if keep_reactions {
                msg.reactions = cached.reactions.clone();
            }
            // A thread started from a message has the message's id.
            let unhooked = (cached.flags.contains(MessageFlags::HAS_THREAD)
                && !msg.flags.contains(MessageFlags::HAS_THREAD))
            .then(|| msg.thread_id().unwrap_or(&msg.id).to_owned());
            (mem::replace(cached, msg), unhooked)
        };
        // Only now: the delete takes the message map's lock the ring held.
        if let Some(thread_id) = unhooked {
            self.delete_channel(guild_id.as_deref(), &thread_id);
        }
        Some(old)
    }

    /// Remove a message from its channel ring.
    pub(crate) fn remove_message(&self, channel_id: &str, message_id: &str) -> Option<Message> {
        self.messages.get_mut(channel_id)?.remove(message_id)
    }

    /// Apply a MESSAGE_REACTION_ADD, _ADD_MANY, _REMOVE, _REMOVE_ALL or
    /// _REMOVE_EMOJI to the reactions of the cached message it names.
    pub(crate) fn update_reactions(&self, event_type: &str, payload: &Value) {
        let (Some(channel_id), Some(message_id)) = (
            payload["channel_id"].as_str(),
            payload["message_id"].as_str(),
        ) else {
            return;
        };
        let me = self.current_user_id();
        let own = |user_id: &Value| me.is_some() && user_id.as_str() == me.as_deref();
        let Some(mut ring) = self.messages.get_mut(channel_id) else {
            return;
        };
        let Some(message) = ring.get_mut(message_id) else {
            return;
        };
        let reactions = &mut message.reactions;
        let emoji = Emoji::deserialize(&payload["emoji"]).unwrap_or_default();
        let burst = payload["burst"] == true;
        match event_type {
            "MESSAGE_REACTION_ADD" => {
                add_reaction(reactions, &emoji, burst, own(&payload["user_id"]))
            }
            "MESSAGE_REACTION_ADD_MANY" => {
                let batches = payload["reactions"].as_array().into_iter().flatten();
                for batch in batches {
                    let emoji = Emoji::deserialize(&batch["emoji"]).unwrap_or_default();
                    let users = batch["users"].as_array().into_iter().flatten();
                    for user_id in users {
                        add_reaction(reactions, &emoji, false, own(user_id));
                    }
                }
            }
            "MESSAGE_REACTION_REMOVE" => {
                remove_reaction(reactions, &emoji, burst, own(&payload["user_id"]));
            }
            "MESSAGE_REACTION_REMOVE_ALL" => reactions.clear(),
            "MESSAGE_REACTION_REMOVE_EMOJI" => reactions.retain(|r| !same_emoji(&r.emoji, &emoji)),
            _ => {}
        }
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

    /// Start a new session epoch from a READY payload and cache what it
    /// carries: a user session's guilds, the deduplicated `users`
    /// (DEDUPE_USER_OBJECTS capability), read states and presences.
    ///
    /// A bot's READY lists only unavailable guild stubs, which are skipped;
    /// its guilds arrive later through GUILD_CREATE. READY starts a new
    /// session and lists all of its guilds, so cached guilds it does not
    /// list are gone.
    pub(crate) fn update_from_ready(&self, ready: &Value) {
        // Nothing missed since the last session is replayed: see the module
        // docs.
        self.messages.clear();
        self.epoch.fetch_add(1, Ordering::AcqRel);
        if let Ok(mut me) = self.current_user_id.lock() {
            *me = ready["user"]["id"].as_str().map(str::to_owned);
        }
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
                if let Ok(user) = User::deserialize(user) {
                    self.upsert_user(user);
                }
            }
        }

        let read_state = ReadState::deserialize(&ready["read_state"]).ok();
        // A partial read state lists only what changed.
        if !read_state.as_ref().is_some_and(|r| r.partial) {
            self.read_states.clear();
        }
        let channels = read_state
            .into_iter()
            .flat_map(|r| r.entries)
            .filter(|e| e.read_state_type == 0);
        for entry in channels {
            let state = ChannelReadState {
                entry,
                ack_version: None,
            };
            self.read_states.insert(state.entry.id.clone(), state);
        }

        self.presences.clear();
        if let Some(presences) = ready["presences"].as_array() {
            for presence in presences {
                self.update_presence(presence);
            }
        }
    }

    /// Cache a gateway guild (from READY or GUILD_CREATE) with its channels,
    /// threads and roles. An unavailable guild carries nothing to cache.
    pub(crate) fn upsert_gateway_guild(&self, payload: &Value) {
        if payload["unavailable"] != true {
            self.store_guild(payload, payload);
        }
    }

    /// Apply a MESSAGE_ACK unless the channel's read state took a newer ack,
    /// as a RESUME may replay an older one. The version, not the message id,
    /// decides: marking a channel unread acks an older message.
    pub(crate) fn apply_message_ack(&self, payload: &Value) {
        let Ok(ack) = MessageAckEvent::deserialize(payload) else {
            return;
        };
        let mut state = self
            .read_states
            .entry(ack.channel_id.clone())
            .or_insert_with(|| ChannelReadState {
                entry: ReadStateEntry {
                    id: ack.channel_id,
                    read_state_type: 0,
                    last_message_id: None,
                    mention_count: 0,
                },
                ack_version: None,
            });
        if state
            .ack_version
            .is_some_and(|version| version > ack.version)
        {
            return;
        }
        state.entry.last_message_id = Some(ack.message_id);
        state.entry.mention_count = ack.mention_count.unwrap_or(0);
        state.ack_version = Some(ack.version);
    }

    /// Cache the presence a PRESENCE_UPDATE or a READY `presences` entry
    /// carries.  No-op if `cache_users` is false.
    pub(crate) fn update_presence(&self, payload: &Value) {
        if !self.settings.cache_users {
            return;
        }
        if let Ok(presence) = PresenceUpdateEvent::deserialize(payload) {
            self.sweep_if_due();
            self.presences
                .insert(presence.user.id.clone(), Timed::new(presence));
        }
    }

    /// Cache the friends' presences of READY_SUPPLEMENTAL's
    /// `merged_presences`, which name the user by `user_id` rather than with
    /// a `user` object. An entry that does not parse is skipped.
    pub(crate) fn update_from_ready_supplemental(&self, supplemental: &Value) {
        let Some(friends) = supplemental["merged_presences"]["friends"].as_array() else {
            return;
        };
        for friend in friends {
            let mut presence = friend.clone();
            if let Some(fields) = presence.as_object_mut() {
                if !fields.contains_key("user") {
                    let user = serde_json::json!({ "id": friend["user_id"] });
                    fields.insert("user".to_owned(), user);
                }
            }
            self.update_presence(&presence);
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
                self.store_guild(&Value::Object(fields), payload);
            }
            _ => {
                let roles = Vec::<Role>::deserialize(&payload["roles"]);
                if let (Some(id), Ok(roles)) = (payload["id"].as_str(), roles) {
                    self.replace_guild_roles(id, &roles);
                }
            }
        }
    }

    /// Cache a channel from CHANNEL_CREATE or CHANNEL_UPDATE, or a thread,
    /// also in its cached guild's `channels` or `threads` list.
    pub(crate) fn update_channel(&self, channel: Channel) {
        let guild_id = channel.guild_id.as_deref();
        if let Some(mut guild) = guild_id.and_then(|id| self.guilds.get_mut(id)) {
            let guild = &mut guild.value;
            let channels = if channel.is_thread() {
                &mut guild.threads
            } else {
                &mut guild.channels
            };
            match channels.iter_mut().find(|c| c.id == channel.id) {
                Some(slot) => *slot = channel.clone(),
                None => channels.push(channel.clone()),
            }
        }
        self.upsert_channel(channel);
    }

    /// Cache a thread from THREAD_CREATE or THREAD_UPDATE. THREAD_UPDATE
    /// carries no `member`, so the user's cached membership is kept.
    pub(crate) fn update_thread(&self, mut thread: Channel) {
        if thread.member.is_none() {
            thread.member = self
                .channels
                .get(&thread.id)
                .and_then(|cached| cached.member.clone());
        }
        self.update_channel(thread);
    }

    /// Apply a THREAD_LIST_SYNC: the active threads of the parent channels in
    /// `channel_ids`, or of the whole guild when it has none, become the ones
    /// it lists. A cached thread it omits is dropped with its messages,
    /// unless it is archived, since the sync lists only active threads.
    pub(crate) fn sync_threads(&self, payload: &Value) {
        let Some(guild_id) = payload["guild_id"].as_str() else {
            return;
        };
        let parents: Option<HashSet<&str>> = payload["channel_ids"]
            .as_array()
            .map(|ids| ids.iter().filter_map(Value::as_str).collect());
        // The user's memberships of the synced threads, by thread id.
        let joined: HashMap<&str, &Value> = payload["members"]
            .as_array()
            .into_iter()
            .flatten()
            .filter_map(|m| Some((m["id"].as_str()?, m)))
            .collect();
        let mut threads: Vec<Channel> = Vec::new();
        for raw in payload["threads"].as_array().into_iter().flatten() {
            let Ok(mut thread) = Channel::deserialize(raw) else {
                continue;
            };
            thread.guild_id.get_or_insert_with(|| guild_id.to_owned());
            if thread.member.is_none() {
                thread.member = joined
                    .get(thread.id.as_str())
                    .and_then(|m| ThreadMember::deserialize(*m).ok());
            }
            threads.push(thread);
        }

        let listed: HashSet<&str> = threads.iter().map(|t| t.id.as_str()).collect();
        let stale = |c: &Channel| {
            c.is_thread()
                && !listed.contains(c.id.as_str())
                && c.thread_metadata.as_ref().is_none_or(|m| !m.archived)
                && parents.as_ref().is_none_or(|parents| {
                    c.parent_id
                        .as_deref()
                        .is_some_and(|id| parents.contains(id))
                })
        };
        self.remove_guild_channels(guild_id, |c| !stale(c));
        if let Some(mut guild) = self.guilds.get_mut(guild_id) {
            guild.value.threads.retain(|t| !stale(t));
        }
        for thread in threads {
            self.update_channel(thread);
        }
    }

    /// Apply a THREAD_MEMBER_UPDATE, the user's own membership of a cached
    /// thread.
    pub(crate) fn update_thread_member(&self, payload: &Value) {
        let Some(mut thread) = payload["id"].as_str().and_then(|id| self.channel(id)) else {
            return;
        };
        if let Ok(member) = ThreadMember::deserialize(payload) {
            thread.member = Some(member);
            self.update_channel(thread);
        }
    }

    /// Apply a THREAD_MEMBERS_UPDATE to a cached thread: its member count,
    /// and the user's membership when the user joined or left.
    pub(crate) fn update_thread_members(&self, payload: &Value) {
        let Some(mut thread) = payload["id"].as_str().and_then(|id| self.channel(id)) else {
            return;
        };
        let count = payload["member_count"].as_u64();
        if let Some(count) = count.and_then(|c| u32::try_from(c).ok()) {
            thread.member_count = Some(count);
        }
        if let Some(me) = self.current_user_id() {
            let is_me = |id: &Value| id.as_str() == Some(me.as_str());
            let added = payload["added_members"].as_array();
            if let Some(member) = added.and_then(|a| a.iter().find(|m| is_me(&m["user_id"]))) {
                thread.member = ThreadMember::deserialize(member).ok();
            }
            let removed = payload["removed_member_ids"].as_array();
            if removed.is_some_and(|ids| ids.iter().any(is_me)) {
                thread.member = None;
            }
        }
        self.update_channel(thread);
    }

    /// Remove a channel or thread on CHANNEL_DELETE or THREAD_DELETE, with
    /// its messages, also from its cached guild's `channels` or `threads`
    /// list.
    pub(crate) fn delete_channel(&self, guild_id: Option<&str>, channel_id: &str) {
        if let Some(mut guild) = guild_id.and_then(|id| self.guilds.get_mut(id)) {
            guild.value.channels.retain(|c| c.id != channel_id);
            guild.value.threads.retain(|c| c.id != channel_id);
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

    /// Cache `guild`, and the channels, threads and roles `payload` itself
    /// carries.
    ///
    /// Lists `guild` keeps from the cached guild are already in the per-id
    /// channel and role caches, which may hold newer entries.
    fn store_guild(&self, guild: &Value, payload: &Value) {
        let guild = match Guild::deserialize(guild) {
            Ok(guild) => guild,
            Err(e) => {
                warn!(guild_id = ?payload["id"].as_str(), error = %e, "Failed to cache guild");
                return;
            }
        };
        // A payload's channel, thread or role list is the guild's whole list,
        // so a cached entry it lacks was deleted, e.g. while the session was
        // down. A user session's READY lists only the threads the user joined.
        if payload.get("channels").is_some() {
            self.replace_guild_channels(&guild.id, &guild.channels, |c| !c.is_thread());
        }
        if payload.get("threads").is_some() {
            self.replace_guild_channels(&guild.id, &guild.threads, Channel::is_thread);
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

    /// Cache `channels` as all the channels of `guild_id` that `in_list`
    /// selects, dropping its cached ones that `channels` lacks.
    fn replace_guild_channels(
        &self,
        guild_id: &str,
        channels: &[Channel],
        in_list: impl Fn(&Channel) -> bool,
    ) {
        let listed: HashSet<&str> = channels.iter().map(|c| c.id.as_str()).collect();
        self.remove_guild_channels(guild_id, |c| !in_list(c) || listed.contains(c.id.as_str()));
        for channel in channels {
            self.upsert_channel(channel.clone());
        }
    }

    /// Remove the cached channels of `guild_id` for which `keep` is false,
    /// with their messages.
    fn remove_guild_channels(&self, guild_id: &str, keep: impl Fn(&Channel) -> bool) {
        self.channels.retain(|id, channel| {
            let drop = channel.guild_id.as_deref() == Some(guild_id) && !keep(channel);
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

    /// Evicts expired guilds, users and presences if a TTL has passed since
    /// the last sweep, so entries nobody reads again do not stay forever.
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
        self.evict_expired(&self.presences);
    }

    /// The current user's id, from the last READY.
    fn current_user_id(&self) -> Option<String> {
        self.current_user_id.lock().ok()?.clone()
    }
}

/// Whether two reaction emojis are the same: custom ones by id, others by
/// name.
fn same_emoji(a: &Emoji, b: &Emoji) -> bool {
    match (&a.id, &b.id) {
        (Some(a), Some(b)) => a == b,
        (None, None) => a.name == b.name,
        _ => false,
    }
}

/// Count a reaction with `emoji` into `reactions`; `own` when the current
/// user added it.
fn add_reaction(reactions: &mut Vec<Reaction>, emoji: &Emoji, burst: bool, own: bool) {
    let Some(reaction) = reactions.iter_mut().find(|r| same_emoji(&r.emoji, emoji)) else {
        reactions.push(Reaction {
            count: 1,
            me: own && !burst,
            emoji: emoji.clone(),
            count_details: Some(ReactionCountDetails {
                burst: u64::from(burst),
                normal: u64::from(!burst),
            }),
            me_burst: Some(own && burst),
            burst_colors: None,
        });
        return;
    };
    let mine = if burst {
        reaction.me_burst.get_or_insert(false)
    } else {
        &mut reaction.me
    };
    // The user reacts once per emoji and kind, so this is a replay, as a
    // RESUME sends.
    if own && *mine {
        return;
    }
    *mine |= own;
    reaction.count += 1;
    if let Some(details) = &mut reaction.count_details {
        if burst {
            details.burst += 1;
        } else {
            details.normal += 1;
        }
    }
}

/// Take a reaction with `emoji` out of `reactions`, dropping it at a count
/// of 0; `own` when the current user removed it.
fn remove_reaction(reactions: &mut Vec<Reaction>, emoji: &Emoji, burst: bool, own: bool) {
    let Some(reaction) = reactions.iter_mut().find(|r| same_emoji(&r.emoji, emoji)) else {
        return;
    };
    let mine = if burst {
        reaction.me_burst.get_or_insert(false)
    } else {
        &mut reaction.me
    };
    // The user has no such reaction to remove: a replay.
    if own && !*mine {
        return;
    }
    *mine &= !own;
    reaction.count = reaction.count.saturating_sub(1);
    if let Some(details) = &mut reaction.count_details {
        if burst {
            details.burst = details.burst.saturating_sub(1);
        } else {
            details.normal = details.normal.saturating_sub(1);
        }
    }
    reactions.retain(|r| r.count > 0);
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
        // t1 is a thread of g1 that the cache never listed.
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

    /// A public thread `id` of g1 under `parent`.
    fn thread(id: &str, parent: &str, archived: bool) -> Value {
        serde_json::json!({
            "id": id, "type": 11, "guild_id": "g1", "parent_id": parent,
            "thread_metadata": {
                "archived": archived, "auto_archive_duration": 1440,
                "archive_timestamp": "2026-01-01T00:00:00+00:00", "locked": false
            }
        })
    }

    /// The membership of user `user_id` in thread `id`.
    fn thread_member(id: &str, user_id: &str) -> Value {
        serde_json::json!({
            "id": id, "user_id": user_id, "join_timestamp": "2026-01-01T00:00:00+00:00", "flags": 1
        })
    }

    #[test]
    fn threads_are_cached_from_guild_payloads_and_thread_events() {
        let cache = Cache::new();
        let mut joined = thread("t1", "c1", false);
        joined["member"] = thread_member("t1", "u1");
        cache.update_from_ready(&serde_json::json!({
            "user": { "id": "u1", "username": "me" },
            "guilds": [{
                "id": "g1",
                "channels": [{ "id": "c1", "type": 0, "guild_id": "g1" }],
                "threads": [joined, thread("t2", "c1", false)]
            }]
        }));
        assert_eq!(cache.guild("g1").expect("READY caches g1").threads.len(), 2);
        assert!(cache.channel("t1").and_then(|t| t.member).is_some());

        let mut renamed = thread("t1", "c1", false);
        renamed["name"] = "renamed".into();
        cache.update_thread(Channel::deserialize(&renamed).expect("thread parses"));
        let t1 = cache.channel("t1").expect("t1 stays cached");
        assert_eq!(t1.name.as_deref(), Some("renamed"));
        assert!(t1.member.is_some(), "THREAD_UPDATE carries no membership");

        cache.update_thread_members(&serde_json::json!({
            "id": "t1", "guild_id": "g1", "member_count": 4, "removed_member_ids": ["u1"]
        }));
        let t1 = cache.channel("t1").expect("t1 stays cached");
        assert_eq!(t1.member_count, Some(4));
        assert!(t1.member.is_none(), "the user left t1");
        cache.update_thread_member(&thread_member("t2", "u1"));
        assert!(cache.channel("t2").and_then(|t| t.member).is_some());

        cache.delete_channel(Some("g1"), "t2");
        assert!(cache.channel("t2").is_none());
        let guild = cache.guild("g1").expect("g1 stays cached");
        let threads: Vec<(String, Option<String>)> =
            guild.threads.into_iter().map(|t| (t.id, t.name)).collect();
        assert_eq!(threads, [("t1".to_string(), Some("renamed".to_string()))]);
        assert_eq!(guild.channels.len(), 1, "threads stay out of `channels`");
    }

    #[test]
    fn an_update_that_takes_has_thread_off_a_message_drops_its_thread() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&serde_json::json!({
            "id": "g1",
            "threads": [thread("m1", "c1", false), thread("m2", "c1", false)]
        }));
        let message = |id: &str, flags: MessageFlags| {
            let mut msg = make_msg("c1", id, "hi");
            msg.guild_id = Some("g1".to_string());
            msg.flags = flags;
            msg
        };
        cache.upsert_message(message("m1", MessageFlags::HAS_THREAD));
        cache.upsert_message(message("m2", MessageFlags::empty()));

        cache.update_message(message("m2", MessageFlags::empty()), true);
        assert!(
            cache.channel("m2").is_some(),
            "an edit of a message the cache never saw with a thread drops nothing"
        );
        cache.update_message(message("m1", MessageFlags::HAS_THREAD), true);
        assert!(cache.channel("m1").is_some(), "the thread is still there");
        cache.update_message(message("m1", MessageFlags::empty()), true);
        assert!(cache.channel("m1").is_none(), "the thread was deleted");
        let threads: Vec<String> = cache
            .guild("g1")
            .expect("g1 stays cached")
            .threads
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(threads, ["m2"]);
        assert!(
            cache.message("c1", "m1").is_some(),
            "the message itself stays"
        );
    }

    #[test]
    fn thread_list_sync_replaces_the_active_threads_of_its_parents() {
        let cache = Cache::new();
        cache.upsert_gateway_guild(&serde_json::json!({
            "id": "g1",
            "threads": [
                thread("t1", "c1", false),
                thread("t2", "c1", true),
                thread("t3", "c2", false)
            ]
        }));
        let mut msg = make_msg("t1", "m1", "hi");
        msg.guild_id = Some("g1".to_string());
        cache.upsert_message(msg);

        cache.sync_threads(&serde_json::json!({
            "guild_id": "g1",
            "channel_ids": ["c1"],
            "threads": [thread("t4", "c1", false)],
            "members": [thread_member("t4", "u1")]
        }));
        assert!(
            cache.channel("t1").is_none(),
            "c1's sync no longer lists t1"
        );
        assert!(
            cache.message("t1", "m1").is_none(),
            "t1's messages go with it"
        );
        assert!(
            cache.channel("t2").is_some(),
            "a sync lists only active threads"
        );
        assert!(cache.channel("t3").is_some(), "c2 was not synced");
        assert!(cache.channel("t4").and_then(|t| t.member).is_some());
        let threads: Vec<String> = cache
            .guild("g1")
            .expect("g1 stays cached")
            .threads
            .into_iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(threads, ["t2", "t3", "t4"]);

        // Without `channel_ids` a sync covers the whole guild.
        cache.sync_threads(&serde_json::json!({
            "guild_id": "g1", "threads": [thread("t4", "c1", false)]
        }));
        assert!(cache.channel("t3").is_none());
        assert!(cache.channel("t4").is_some());
    }

    #[test]
    fn an_update_replaces_only_a_cached_message_and_returns_the_old_one() {
        let cache = Cache::new();
        for id in ["10", "20", "30"] {
            cache.upsert_message(make_msg("ch1", id, "v1"));
        }
        // An edit of an old message the ring does not hold.
        assert!(cache
            .update_message(make_msg("ch1", "5", "edited"), false)
            .is_none());
        let ids: Vec<String> = cache
            .channel_messages("ch1")
            .into_iter()
            .map(|m| m.id)
            .collect();
        assert_eq!(
            ids,
            ["10", "20", "30"],
            "channel_messages stays oldest first"
        );

        let old = cache
            .update_message(make_msg("ch1", "20", "v2"), false)
            .expect("20 is cached");
        assert_eq!(old.content, "v1", "listeners get the replaced version");
        assert_eq!(
            cache.message("ch1", "20").map(|m| m.content).as_deref(),
            Some("v2")
        );
    }

    #[test]
    fn reaction_events_update_the_cached_message() {
        let cache = Cache::new();
        cache.update_from_ready(&serde_json::json!({ "user": { "id": "me", "username": "me" } }));
        cache.upsert_message(make_msg("ch1", "m1", "hi"));
        let reaction = |user_id: &str| {
            serde_json::json!({
                "channel_id": "ch1", "message_id": "m1", "user_id": user_id, "burst": false,
                "emoji": { "id": null, "name": "a" }
            })
        };
        let reactions = || -> Vec<(String, u32, bool, u64)> {
            let message = cache.message("ch1", "m1").expect("m1 stays cached");
            let reactions = message.reactions.into_iter();
            reactions
                .map(|r| {
                    let normal = r.count_details.map_or(0, |d| d.normal);
                    (r.emoji.name.unwrap_or_default(), r.count, r.me, normal)
                })
                .collect()
        };

        cache.update_reactions("MESSAGE_REACTION_ADD", &reaction("u2"));
        cache.update_reactions("MESSAGE_REACTION_ADD", &reaction("me"));
        cache.update_reactions("MESSAGE_REACTION_ADD", &reaction("me"));
        cache.update_reactions(
            "MESSAGE_REACTION_ADD_MANY",
            &serde_json::json!({
                "channel_id": "ch1", "message_id": "m1",
                "reactions": [{ "emoji": { "id": "e1", "name": "b" }, "users": ["u2", "u3"] }]
            }),
        );
        assert_eq!(
            reactions(),
            [
                ("a".to_string(), 2, true, 2),
                ("b".to_string(), 2, false, 2)
            ],
            "the user's own reaction counts once, as a RESUME may replay it"
        );

        cache.update_message(make_msg("ch1", "m1", "edited"), true);
        cache.update_reactions("MESSAGE_REACTION_REMOVE", &reaction("me"));
        assert_eq!(
            reactions(),
            [
                ("a".to_string(), 1, false, 1),
                ("b".to_string(), 2, false, 2)
            ],
            "an edit without `reactions` keeps them"
        );

        cache.update_reactions(
            "MESSAGE_REACTION_REMOVE_EMOJI",
            &serde_json::json!({
                "channel_id": "ch1", "message_id": "m1", "emoji": { "id": "e1", "name": "b" }
            }),
        );
        cache.update_reactions("MESSAGE_REACTION_REMOVE", &reaction("u2"));
        assert!(reactions().is_empty(), "a reaction goes at a count of 0");
        cache.update_reactions("MESSAGE_REACTION_ADD", &reaction("u2"));
        cache.update_reactions(
            "MESSAGE_REACTION_REMOVE_ALL",
            &serde_json::json!({ "channel_id": "ch1", "message_id": "m1" }),
        );
        assert!(reactions().is_empty());
    }

    #[test]
    fn a_ready_starts_a_new_epoch_without_the_old_messages() {
        let cache = Cache::new();
        assert_eq!(cache.epoch(), 0);
        cache.update_from_ready(&serde_json::json!({ "guilds": [gateway_guild("g1")] }));
        cache.upsert_message(make_msg("c-g1", "m1", "before the gap"));
        // A new session: nothing missed since the last one is replayed.
        cache.update_from_ready(&serde_json::json!({ "guilds": [gateway_guild("g1")] }));
        assert_eq!(cache.epoch(), 2);
        assert_eq!(cache.message_count(), 0);
        assert!(cache.channel("c-g1").is_some());
    }

    #[test]
    fn read_states_are_reseeded_by_ready_and_moved_by_newer_acks() {
        let cache = Cache::new();
        cache.update_from_ready(&serde_json::json!({
            "read_state": {
                "version": 5,
                "partial": false,
                "entries": [
                    { "id": "c1", "last_message_id": "10", "mention_count": 2 },
                    { "id": "c2", "last_message_id": "20" },
                    { "id": "e1", "read_state_type": 1 }
                ]
            }
        }));
        let read = |channel_id: &str| {
            cache
                .read_state(channel_id)
                .map(|s| (s.last_message_id.unwrap_or_default(), s.mention_count))
        };
        assert_eq!(read("c1"), Some(("10".to_string(), 2)));
        assert!(read("e1").is_none(), "only channel read states are kept");

        let ack = |message_id: &str, version: u64| {
            serde_json::json!({
                "channel_id": "c1", "message_id": message_id, "version": version,
                "flags": 0, "last_viewed": null
            })
        };
        cache.apply_message_ack(&ack("12", 100));
        cache.apply_message_ack(&ack("11", 99));
        assert_eq!(
            read("c1"),
            Some(("12".to_string(), 0)),
            "an older ack, as a RESUME replays, does not move it back"
        );
        cache.apply_message_ack(&ack("9", 101));
        assert_eq!(
            read("c1"),
            Some(("9".to_string(), 0)),
            "marking unread acks an older message with a newer version"
        );

        cache.update_from_ready(&serde_json::json!({
            "read_state": [{ "id": "c2", "last_message_id": "21" }]
        }));
        assert!(read("c1").is_none(), "a READY replaces the read states");
        assert_eq!(read("c2"), Some(("21".to_string(), 0)));
    }

    #[test]
    fn presences_come_from_ready_and_presence_updates() {
        let cache = Cache::new();
        let presence = |user_id: &str, status: &str| serde_json::json!({ "user": { "id": user_id }, "status": status, "activities": [] });
        cache.update_from_ready(&serde_json::json!({
            "presences": [presence("u1", "idle"), presence("u2", "online")]
        }));
        cache.update_presence(&presence("u1", "dnd"));
        assert_eq!(
            cache.presence("u1").map(|p| p.status).as_deref(),
            Some("dnd")
        );
        assert!(cache.presence("u2").is_some());
        cache.update_from_ready(&serde_json::json!({ "presences": [] }));
        assert!(
            cache.presence("u2").is_none(),
            "a READY replaces the presences"
        );

        // The default capabilities send them in READY_SUPPLEMENTAL, by user id.
        cache.update_from_ready_supplemental(&serde_json::json!({
            "merged_presences": { "guilds": [], "friends": [
                { "user_id": "u3", "status": "idle", "activities": [] },
                { "status": "online" },
                "unexpected"
            ] }
        }));
        assert_eq!(
            cache.presence("u3").map(|p| p.status).as_deref(),
            Some("idle")
        );
        assert_eq!(cache.presences.len(), 1, "entries with no user are skipped");
    }

    #[test]
    fn writes_sweep_out_expired_presences() {
        let cache = Cache::with_settings(CacheSettings {
            time_to_live: Some(Duration::from_millis(20)),
            ..CacheSettings::default()
        });
        let presence =
            |user_id: &str| serde_json::json!({ "user": { "id": user_id }, "status": "online" });
        cache.update_presence(&presence("old"));
        std::thread::sleep(Duration::from_millis(30));

        cache.update_presence(&presence("new"));
        assert_eq!(
            cache.presences.len(),
            1,
            "the write swept out the expired presence"
        );
        assert!(cache.presence("new").is_some());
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
