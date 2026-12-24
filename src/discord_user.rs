//! Main DiscordUser client combining HTTP, WebSocket, and event handling

use std::panic::{self, AssertUnwindSafe};
use std::{any::Any, collections::HashMap, sync::Arc};

use serde::Deserialize;
use tokio::sync::{broadcast, RwLock};
use tracing::{debug, error, info, warn};

use crate::{
    client::DiscordHttpClient,
    context::DiscordContext,
    error::Result,
    events::{DispatchEvent, EventEmitter, EventSubscription},
    gateway::Gateway,
    types::*,
};

/// Macro to generate typed event handler methods.
///
/// This macro reduces boilerplate by generating async methods that:
/// 1. Accept a callback function with the appropriate typed event struct
/// 2. Delegate to `on_typed_event_impl` with the event type string
///
/// Usage:
// Not compiled: the macro is private to this module, so a doctest cannot call it.
/// ```ignore
/// impl_typed_event_handlers! {
///     /// Doc comment
///     method_name => "EVENT_TYPE", EventStruct;
/// }
/// ```
macro_rules! impl_typed_event_handlers {
    ($(
        $(#[$meta:meta])*
        $method:ident => $event_type:literal, $event_struct:ty
    );* $(;)?) => {
        $(
            $(#[$meta])*
            pub async fn $method<F>(&self, callback: F) -> EventSubscription
            where
                F: Fn($event_struct) + Send + Sync + 'static,
            {
                self.on_typed_event_impl($event_type, callback).await
            }
        )*
    };
}

/// Main Discord self-bot client
pub struct DiscordUser {
    /// HTTP client for API requests
    http: DiscordHttpClient,
    /// WebSocket gateway connection
    gateway: Option<Gateway>,
    /// Event emitter for dispatch events
    events: EventEmitter,
    /// Current user data (populated after READY)
    user: Arc<RwLock<Option<User>>>,
    /// Friend list / relationships
    relationships: Arc<RwLock<Vec<Relationship>>>,
    /// The account's sessions, from READY and the latest SESSIONS_REPLACE.
    sessions: Arc<RwLock<Vec<Session>>>,
    /// Broadcast receiver for gateway events
    event_receiver: Option<broadcast::Receiver<DispatchEvent>>,
    /// Status IDENTIFY sets; `None` keeps the account's saved status (user
    /// tokens) or IDENTIFYs as online (bot tokens).
    custom_status: Option<UserStatus>,
    /// Maximum number of reconnect attempts
    max_reconnect_attempts: u32,
    /// Size of the event buffer
    event_buffer_size: usize,
    /// Gateway capabilities bitfield sent in a user-token IDENTIFY. Unrelated
    /// to intents; bot tokens send none.
    capabilities: u32,
    /// Gateway intents. A bot token always sends intents, every
    /// non-privileged one when this is `None`; a user token sends them only
    /// when this is `Some`.
    intents: Option<u64>,
    /// Configures the gateway `init()` builds; see [`Self::with_gateway_config`].
    gateway_config: Option<GatewayConfig>,
    /// In-memory event-driven cache (guilds, users, messages)
    #[cfg(feature = "cache")]
    cache: crate::cache::Cache,
}

/// What [`DiscordUser::with_gateway_config`] runs on the gateway.
type GatewayConfig = Arc<dyn Fn(Gateway) -> Gateway + Send + Sync>;

// Implement CacheHttp — DiscordUser has both a cache and an HTTP client.
#[cfg(feature = "cache")]
impl crate::cache_http::CacheHttp for DiscordUser {
    fn http(&self) -> &crate::client::DiscordHttpClient {
        &self.http
    }
    fn cache(&self) -> Option<&crate::cache::Cache> {
        Some(&self.cache)
    }
}

// Implement DiscordContext to provide access to core services
impl DiscordContext for DiscordUser {
    fn http(&self) -> &DiscordHttpClient {
        &self.http
    }

    fn events(&self) -> &EventEmitter {
        &self.events
    }

    fn gateway(&self) -> Option<&Gateway> {
        self.gateway.as_ref()
    }
}

impl DiscordUser {
    /// Create a new DiscordUser with a token
    pub fn new(token: impl Into<String>) -> Self {
        let token = token.into();
        Self {
            http: DiscordHttpClient::new(&token, None, false),
            gateway: None,
            events: EventEmitter::new(),
            user: Arc::new(RwLock::new(None)),
            relationships: Arc::new(RwLock::new(Vec::new())),
            sessions: Arc::new(RwLock::new(Vec::new())),
            event_receiver: None,
            custom_status: None,
            max_reconnect_attempts: 5,
            event_buffer_size: 256,
            capabilities: 16381,
            intents: None,
            gateway_config: None,
            #[cfg(feature = "cache")]
            cache: crate::cache::Cache::new(),
        }
    }

    /// Create a new DiscordUser with custom headers
    pub fn with_headers(headers: HashMap<String, String>) -> Option<Self> {
        let http = DiscordHttpClient::with_headers(headers.clone(), None, false)?;
        let _token = headers
            .iter()
            .find(|(k, _)| k.to_lowercase() == "authorization")
            .map(|(_, v)| v.clone())?;

        Some(Self {
            http,
            gateway: None,
            events: EventEmitter::new(),
            user: Arc::new(RwLock::new(None)),
            relationships: Arc::new(RwLock::new(Vec::new())),
            sessions: Arc::new(RwLock::new(Vec::new())),
            event_receiver: None,
            custom_status: None,
            max_reconnect_attempts: 5,
            event_buffer_size: 256,
            capabilities: 16381,
            intents: None,
            gateway_config: None,
            #[cfg(feature = "cache")]
            cache: crate::cache::Cache::new(),
        })
    }

    /// Set the status IDENTIFY sets on every new session.
    ///
    /// Without it a user token's IDENTIFY carries no presence, so the session
    /// takes the status saved in the account's settings; a bot token
    /// IDENTIFYs as online. A status set at runtime (`set_status`,
    /// `set_activity`) replaces it in every later IDENTIFY.
    pub fn with_status(mut self, status: UserStatus) -> Self {
        self.custom_status = Some(status);
        self
    }

    /// Set the gateway capabilities bitfield sent in a user-token IDENTIFY.
    ///
    /// Capabilities are unrelated to [`GatewayIntents`]. The default value
    /// (`16381`) matches what the Discord web client sends. A bot token
    /// (`Bot ` prefix) IDENTIFYs as a bot and sends no capabilities, so this
    /// has no effect for it.
    pub fn with_capabilities(mut self, capabilities: u32) -> Self {
        self.capabilities = capabilities;
        self
    }

    /// Set the gateway `intents` bitmask sent in IDENTIFY.
    ///
    /// A bot token (`Bot ` prefix) always sends intents, as Discord requires
    /// for bots on gateway v8 and above. When this is unset, it sends every
    /// non-privileged intent. A user token sends intents only when this is
    /// set; leave it unset for user tokens, which rely on `capabilities`.
    ///
    /// Privileged intents (`MESSAGE_CONTENT`, `GUILD_MEMBERS`,
    /// `GUILD_PRESENCES`) must also be enabled in the Developer Portal
    /// before being requested here, or the gateway closes with 4014
    /// "Disallowed intents".
    pub fn with_intents(mut self, intents: u64) -> Self {
        self.intents = Some(intents);
        self
    }

    /// Configure the [`Gateway`] that [`Self::init`] builds, before it
    /// connects, for what `DiscordUser` has no option of its own for:
    /// [`Gateway::with_session`] to RESUME a stored session,
    /// [`Gateway::with_compression`], [`Gateway::with_connect_timeout`],
    /// [`Gateway::with_hooks`] and the like. It runs on every `init()`, after
    /// the status, capabilities, intents and build-number client are set.
    /// Read the session to store through [`DiscordContext::gateway`] and
    /// [`Gateway::session_snapshot`].
    ///
    /// # Example
    /// ```no_run
    /// use std::time::Duration;
    ///
    /// use discord_user::gateway::CompressionKind;
    /// use discord_user::DiscordUser;
    ///
    /// let user = DiscordUser::new("token").with_gateway_config(|gateway| {
    ///     gateway
    ///         .with_compression(CompressionKind::Zlib)
    ///         .with_connect_timeout(Duration::from_secs(60))
    /// });
    /// ```
    pub fn with_gateway_config(
        mut self,
        configure: impl Fn(Gateway) -> Gateway + Send + Sync + 'static,
    ) -> Self {
        self.gateway_config = Some(Arc::new(configure));
        self
    }

    /// Initialize the WebSocket connection
    pub async fn init(&mut self) -> Result<()> {
        use crate::operations::RelationshipOps;

        let (mut gateway, event_receiver) = Gateway::new_with_capabilities(
            self.http.token(),
            self.custom_status,
            self.event_buffer_size,
            self.capabilities,
        );
        if let Some(intents) = self.intents {
            gateway = gateway.with_intents(intents);
        }
        // The build number is fetched through the REST client, so a
        // configured proxy carries it too, and each connect attempt retries a
        // failed fetch.
        gateway = gateway.with_build_number_http(self.http.reqwest_client().clone());
        if let Some(configure) = &self.gateway_config {
            gateway = configure(gateway);
        }

        gateway
            .connect_with_auto_reconnect(self.max_reconnect_attempts)
            .await?;

        self.gateway = Some(gateway);
        self.event_receiver = Some(event_receiver);

        // Fetch initial relationships. Bots have none, and the endpoint
        // rejects bot tokens.
        if !crate::gateway::is_bot_token(&self.http.token()) {
            if let Ok(rels) = self.get_my_relationship().await {
                *self.relationships.write().await = rels;
            }
        }

        // Start event processing
        self.start_event_processing();

        info!("DiscordUser initialized and connected");
        Ok(())
    }

    /// Start background task to process gateway events
    fn start_event_processing(&mut self) {
        if let Some(mut receiver) = self.event_receiver.take() {
            let events = self.events.clone();
            let user = Arc::clone(&self.user);
            let relationships = Arc::clone(&self.relationships);
            let sessions = Arc::clone(&self.sessions);
            #[cfg(feature = "cache")]
            let cache = self.cache.clone();

            tokio::spawn(async move {
                loop {
                    match receiver.recv().await {
                        Ok(mut event) => {
                            normalize_dispatch(&event.event_type, &mut event.data);
                            // Update cache BEFORE dispatching so event handlers
                            // see the updated cache state (matches serenity's ordering).
                            match event.event_type.as_str() {
                                "READY" => {
                                    handle_ready_event(&event.data, &user, &relationships).await;
                                    store_sessions(&event.data["sessions"], &sessions).await;
                                    #[cfg(feature = "cache")]
                                    cache.update_from_ready(&event.data);
                                }
                                #[cfg(feature = "cache")]
                                "GUILD_CREATE" => cache.upsert_gateway_guild(&event.data),
                                #[cfg(feature = "cache")]
                                "GUILD_UPDATE" => cache.update_guild(&event.data),
                                #[cfg(feature = "cache")]
                                "GUILD_DELETE" => cache.delete_gateway_guild(&event.data),
                                // Cache the message and its author. Both events
                                // carry the whole message, so it is parsed once.
                                // Listeners get the version an update replaced.
                                #[cfg(feature = "cache")]
                                "MESSAGE_CREATE" | "MESSAGE_UPDATE" => {
                                    match Message::deserialize(&event.data) {
                                        Ok(msg) if event.event_type == "MESSAGE_CREATE" => {
                                            cache.upsert_user(msg.author.clone());
                                            cache.upsert_message(msg);
                                        }
                                        Ok(msg) => {
                                            cache.upsert_user(msg.author.clone());
                                            let keep_reactions =
                                                event.data.get("reactions").is_none();
                                            event.cached_message = cache
                                                .update_message(msg, keep_reactions)
                                                .map(Arc::new);
                                        }
                                        // A partial update, such as a link's embed,
                                        // may still name its author.
                                        Err(_) => {
                                            if let Ok(author) =
                                                User::deserialize(&event.data["author"])
                                            {
                                                cache.upsert_user(author);
                                            }
                                        }
                                    }
                                }
                                // Listeners get the deleted message.
                                #[cfg(feature = "cache")]
                                "MESSAGE_DELETE" => {
                                    if let (Some(channel_id), Some(message_id)) = (
                                        event.data["channel_id"].as_str(),
                                        event.data["id"].as_str(),
                                    ) {
                                        event.cached_message = cache
                                            .remove_message(channel_id, message_id)
                                            .map(Arc::new);
                                    }
                                }
                                #[cfg(feature = "cache")]
                                "MESSAGE_DELETE_BULK" => {
                                    let channel_id =
                                        event.data["channel_id"].as_str().unwrap_or("");
                                    if let Some(ids) = event.data["ids"].as_array() {
                                        for id in ids {
                                            if let Some(mid) = id.as_str() {
                                                cache.remove_message(channel_id, mid);
                                            }
                                        }
                                    }
                                }
                                // Cache guild members' user objects
                                #[cfg(feature = "cache")]
                                "MESSAGE_REACTION_ADD"
                                | "MESSAGE_REACTION_ADD_MANY"
                                | "MESSAGE_REACTION_REMOVE"
                                | "MESSAGE_REACTION_REMOVE_ALL"
                                | "MESSAGE_REACTION_REMOVE_EMOJI" => {
                                    cache.update_reactions(&event.event_type, &event.data);
                                }
                                #[cfg(feature = "cache")]
                                "MESSAGE_ACK" => cache.apply_message_ack(&event.data),
                                #[cfg(feature = "cache")]
                                "PRESENCE_UPDATE" => cache.update_presence(&event.data),
                                "SESSIONS_REPLACE" => store_sessions(&event.data, &sessions).await,
                                #[cfg(feature = "cache")]
                                "READY_SUPPLEMENTAL" => {
                                    cache.update_from_ready_supplemental(&event.data)
                                }
                                #[cfg(feature = "cache")]
                                "GUILD_MEMBER_ADD" | "GUILD_MEMBER_UPDATE" => {
                                    if let Ok(member_user) = User::deserialize(&event.data["user"])
                                    {
                                        cache.upsert_user(member_user);
                                    }
                                }
                                // Keep current user up to date
                                #[cfg(feature = "cache")]
                                "USER_UPDATE" => {
                                    if let Ok(updated_user) = User::deserialize(&event.data) {
                                        cache.upsert_user(updated_user);
                                    }
                                }
                                #[cfg(feature = "cache")]
                                "CHANNEL_CREATE" | "CHANNEL_UPDATE" => {
                                    if let Ok(channel) = Channel::deserialize(&event.data) {
                                        cache.update_channel(channel);
                                    }
                                }
                                #[cfg(feature = "cache")]
                                "THREAD_CREATE" | "THREAD_UPDATE" => {
                                    if let Ok(thread) = Channel::deserialize(&event.data) {
                                        cache.update_thread(thread);
                                    }
                                }
                                #[cfg(feature = "cache")]
                                "THREAD_LIST_SYNC" => cache.sync_threads(&event.data),
                                #[cfg(feature = "cache")]
                                "THREAD_MEMBER_UPDATE" => cache.update_thread_member(&event.data),
                                #[cfg(feature = "cache")]
                                "THREAD_MEMBERS_UPDATE" => cache.update_thread_members(&event.data),
                                #[cfg(feature = "cache")]
                                "CHANNEL_DELETE" | "THREAD_DELETE" => {
                                    if let Some(id) = event.data["id"].as_str() {
                                        cache.delete_channel(event.data["guild_id"].as_str(), id);
                                    }
                                }
                                #[cfg(feature = "cache")]
                                "GUILD_ROLE_CREATE" | "GUILD_ROLE_UPDATE" => {
                                    if let Ok(role) = Role::deserialize(&event.data["role"]) {
                                        cache.update_guild_role(
                                            event.data["guild_id"].as_str(),
                                            role,
                                        );
                                    }
                                }
                                #[cfg(feature = "cache")]
                                "GUILD_ROLE_DELETE" => {
                                    if let Some(role_id) = event.data["role_id"].as_str() {
                                        cache.delete_guild_role(
                                            event.data["guild_id"].as_str(),
                                            role_id,
                                        );
                                    }
                                }
                                "RELATIONSHIP_ADD" => {
                                    handle_relationship_add(&event.data, &relationships).await;
                                }
                                "RELATIONSHIP_REMOVE" => {
                                    handle_relationship_remove(&event.data, &relationships).await;
                                }
                                _ => {}
                            }

                            // Dispatch to user listeners
                            events.dispatch(event).await;
                        }
                        Err(broadcast::error::RecvError::Lagged(n)) => {
                            debug!("Event receiver lagged by {} messages", n);
                        }
                        Err(broadcast::error::RecvError::Closed) => {
                            debug!("Event channel closed");
                            break;
                        }
                    }
                }
            });
        }
    }

    /// Get the current user data
    pub async fn get_user(&self) -> Option<User> {
        self.user.read().await.clone()
    }

    /// Get current relationships
    pub async fn get_relationships(&self) -> Vec<Relationship> {
        self.relationships.read().await.clone()
    }

    /// The account's sessions on every device, this one among them, from
    /// READY's `sessions` and the latest SESSIONS_REPLACE; empty before READY
    /// and for a bot. A user session that IDENTIFYs with no status takes the
    /// account's saved one, which these show. A `session_id` lets its holder
    /// RESUME that session, so keep them out of logs.
    pub async fn current_sessions(&self) -> Vec<Session> {
        self.sessions.read().await.clone()
    }

    /// Access the in-memory cache (guilds, users, messages).
    #[cfg(feature = "cache")]
    pub fn cache(&self) -> &crate::cache::Cache {
        &self.cache
    }

    // ==================== Typed Event Handlers ====================
    //
    // These methods are generated by the `impl_typed_event_handlers!` macro
    // to reduce code duplication. Each handler registers a callback for a
    // specific Discord event type with automatic deserialization. Each call
    // runs on its own task, so events that arrive milliseconds apart can run
    // in either order; `on_typed_event_ordered` keeps gateway order.

    impl_typed_event_handlers! {
        // ---- Messages ----
        /// Register a handler for MESSAGE_CREATE events with typed data.
        ///
        /// Each call runs on its own task, so a message's create and its
        /// first edit, often milliseconds apart, can run in either order. See
        /// [`Self::on_typed_event_ordered`] for gateway order.
        on_message_create => "MESSAGE_CREATE", crate::typed_events::MessageCreateEvent;
        /// Register a handler for MESSAGE_UPDATE events with typed data. The
        /// event's `message` holds the whole edited message.
        ///
        /// Each call runs on its own task, so two edits of one message can run
        /// in either order. See [`Self::on_typed_event_ordered`] for gateway
        /// order.
        on_message_update => "MESSAGE_UPDATE", crate::typed_events::MessageUpdateEvent;
        /// Register a handler for MESSAGE_DELETE events with typed data. The
        /// event's `message` holds the deleted message when the cache had it.
        on_message_delete => "MESSAGE_DELETE", crate::typed_events::MessageDeleteEvent;
        /// Register a handler for MESSAGE_DELETE_BULK events with typed data
        on_message_delete_bulk => "MESSAGE_DELETE_BULK", crate::typed_events::MessageDeleteBulkEvent;

        // ---- Reactions ----
        /// Register a handler for MESSAGE_REACTION_ADD events with typed data.
        ///
        /// With the default capabilities, reactions added in quick succession
        /// arrive batched in MESSAGE_REACTION_ADD_MANY instead: register
        /// [`Self::on_reaction_add_many`] too to see every reaction.
        on_reaction_add => "MESSAGE_REACTION_ADD", crate::typed_events::MessageReactionAddEvent;
        /// Register a handler for MESSAGE_REACTION_ADD_MANY events with typed data
        on_reaction_add_many => "MESSAGE_REACTION_ADD_MANY", crate::typed_events::MessageReactionAddManyEvent;
        /// Register a handler for MESSAGE_REACTION_REMOVE events with typed data
        on_reaction_remove => "MESSAGE_REACTION_REMOVE", crate::typed_events::MessageReactionRemoveEvent;
        /// Register a handler for MESSAGE_REACTION_REMOVE_ALL events with typed data
        on_reaction_remove_all => "MESSAGE_REACTION_REMOVE_ALL", crate::typed_events::MessageReactionRemoveAllEvent;
        /// Register a handler for MESSAGE_REACTION_REMOVE_EMOJI events with typed data
        on_reaction_remove_emoji => "MESSAGE_REACTION_REMOVE_EMOJI", crate::typed_events::MessageReactionRemoveEmojiEvent;

        // ---- Typing ----
        /// Register a handler for TYPING_START events with typed data
        on_typing_start => "TYPING_START", crate::typed_events::TypingStartEvent;

        // ---- Relationships ----
        /// Register a handler for RELATIONSHIP_ADD events with typed data
        on_relationship_add => "RELATIONSHIP_ADD", crate::typed_events::RelationshipAddEvent;
        /// Register a handler for RELATIONSHIP_REMOVE events with typed data
        on_relationship_remove => "RELATIONSHIP_REMOVE", crate::typed_events::RelationshipRemoveEvent;

        // ---- Presence ----
        /// Register a handler for PRESENCE_UPDATE events with typed data
        on_presence_update => "PRESENCE_UPDATE", crate::typed_events::PresenceUpdateEvent;

        // ---- Guild members ----
        /// Register a handler for GUILD_MEMBER_ADD events with typed data
        on_guild_member_add => "GUILD_MEMBER_ADD", crate::typed_events::GuildMemberAddEvent;
        /// Register a handler for GUILD_MEMBER_REMOVE events with typed data
        on_guild_member_remove => "GUILD_MEMBER_REMOVE", crate::typed_events::GuildMemberRemoveEvent;
        /// Register a handler for GUILD_MEMBER_UPDATE events with typed data
        on_guild_member_update => "GUILD_MEMBER_UPDATE", crate::typed_events::GuildMemberUpdateEvent;
        /// Register a handler for GUILD_MEMBER_LIST_UPDATE events with typed
        /// data. They arrive only for the channels a guild subscription
        /// names; see [`Gateway::subscribe_guild`](crate::gateway::Gateway::subscribe_guild).
        on_guild_member_list_update => "GUILD_MEMBER_LIST_UPDATE", crate::typed_events::GuildMemberListUpdateEvent;

        // ---- Channels ----
        /// Register a handler for CHANNEL_CREATE events with typed data
        on_channel_create => "CHANNEL_CREATE", crate::typed_events::ChannelCreateEvent;
        /// Register a handler for CHANNEL_UPDATE events with typed data
        on_channel_update => "CHANNEL_UPDATE", crate::typed_events::ChannelUpdateEvent;
        /// Register a handler for CHANNEL_DELETE events with typed data
        on_channel_delete => "CHANNEL_DELETE", crate::typed_events::ChannelDeleteEvent;
        /// Register a handler for CHANNEL_PINS_UPDATE events with typed data
        on_channel_pins_update => "CHANNEL_PINS_UPDATE", crate::typed_events::ChannelPinsUpdateEvent;

        // ---- Guilds ----
        /// Register a handler for GUILD_CREATE events with typed data
        on_guild_create => "GUILD_CREATE", crate::typed_events::GuildCreateEvent;
        /// Register a handler for GUILD_UPDATE events with typed data
        on_guild_update => "GUILD_UPDATE", crate::typed_events::GuildUpdateEvent;
        /// Register a handler for GUILD_DELETE events with typed data
        on_guild_delete => "GUILD_DELETE", crate::typed_events::GuildDeleteEvent;

        // ---- Guild roles ----
        /// Register a handler for GUILD_ROLE_CREATE events with typed data
        on_guild_role_create => "GUILD_ROLE_CREATE", crate::typed_events::GuildRoleCreateEvent;
        /// Register a handler for GUILD_ROLE_UPDATE events with typed data
        on_guild_role_update => "GUILD_ROLE_UPDATE", crate::typed_events::GuildRoleUpdateEvent;
        /// Register a handler for GUILD_ROLE_DELETE events with typed data
        on_guild_role_delete => "GUILD_ROLE_DELETE", crate::typed_events::GuildRoleDeleteEvent;

        // ---- Guild bans ----
        /// Register a handler for GUILD_BAN_ADD events with typed data
        on_guild_ban_add => "GUILD_BAN_ADD", crate::typed_events::GuildBanAddEvent;
        /// Register a handler for GUILD_BAN_REMOVE events with typed data
        on_guild_ban_remove => "GUILD_BAN_REMOVE", crate::typed_events::GuildBanRemoveEvent;

        // ---- Threads ----
        /// Register a handler for THREAD_CREATE events with typed data
        on_thread_create => "THREAD_CREATE", crate::typed_events::ThreadCreateEvent;
        /// Register a handler for THREAD_UPDATE events with typed data
        on_thread_update => "THREAD_UPDATE", crate::typed_events::ThreadUpdateEvent;
        /// Register a handler for THREAD_DELETE events with typed data
        on_thread_delete => "THREAD_DELETE", crate::typed_events::ThreadDeleteEvent;
        /// Register a handler for THREAD_LIST_SYNC events with typed data
        on_thread_list_sync => "THREAD_LIST_SYNC", crate::typed_events::ThreadListSyncEvent;
        /// Register a handler for THREAD_MEMBER_UPDATE events with typed data
        on_thread_member_update => "THREAD_MEMBER_UPDATE", crate::typed_events::ThreadMemberUpdateEvent;
        /// Register a handler for THREAD_MEMBER_LIST_UPDATE events with typed
        /// data. They arrive only for the threads a guild subscription names
        /// in `thread_member_lists`.
        on_thread_member_list_update => "THREAD_MEMBER_LIST_UPDATE", crate::typed_events::ThreadMemberListUpdateEvent;

        // ---- Voice ----
        /// Register a handler for VOICE_STATE_UPDATE events with typed data
        on_voice_state_update => "VOICE_STATE_UPDATE", crate::typed_events::VoiceStateUpdateEvent;

        // ---- User ----
        /// Register a handler for USER_UPDATE events with typed data
        on_user_update => "USER_UPDATE", crate::typed_events::UserUpdateEvent;

        // ---- Interactions ----
        /// Register a handler for INTERACTION_CREATE events with typed data
        on_interaction_create => "INTERACTION_CREATE", crate::typed_events::InteractionCreateEvent;
        /// Register a handler for INTERACTION_SUCCESS events with typed data
        on_interaction_success => "INTERACTION_SUCCESS", crate::typed_events::InteractionSuccessEvent;
        /// Register a handler for INTERACTION_FAILURE events with typed data
        on_interaction_failure => "INTERACTION_FAILURE", crate::typed_events::InteractionFailureEvent;
    }

    /// Internal helper to register a typed event handler with deserialization.
    /// This centralizes the common logic for all typed event handlers.
    async fn on_typed_event_impl<T, F>(
        &self,
        event_type: &'static str,
        callback: F,
    ) -> EventSubscription
    where
        T: serde::de::DeserializeOwned + 'static,
        F: Fn(T) + Send + Sync + 'static,
    {
        self.events
            .on_event(event_type, typed_listener(event_type, callback))
            .await
    }

    /// Register a handler for `event_type` with typed data that runs in
    /// gateway order.
    ///
    /// The `on_*` handlers each run on their own task, so two events that
    /// arrive milliseconds apart, such as a message's create and its first
    /// edit, can reach them in either order. This handler runs inside the
    /// dispatch instead, so the ordered handlers of every event type see
    /// events in the order they arrived, each with the cache updated for its
    /// event and no later one. It holds up every later event while it runs,
    /// so it must return at once; hand slow work to a channel or a task of
    /// your own. It must not panic either: a panic is caught and logged, so
    /// the event loop goes on, but whatever the handler had half done stays
    /// half done.
    ///
    /// `T` is the event's struct, for instance
    /// [`MessageUpdateEvent`](crate::typed_events::MessageUpdateEvent) for
    /// `"MESSAGE_UPDATE"`.
    pub async fn on_typed_event_ordered<T, F>(
        &self,
        event_type: &'static str,
        callback: F,
    ) -> EventSubscription
    where
        T: serde::de::DeserializeOwned + 'static,
        F: Fn(T) + Send + Sync + 'static,
    {
        // The handler runs on the task that updates the cache and dispatches
        // every event, which a panic would end for good.
        let guarded = move |event: T| {
            if panic::catch_unwind(AssertUnwindSafe(|| callback(event))).is_err() {
                error!(event_type, "An ordered event handler panicked");
            }
        };
        self.events
            .on_event_inline(event_type, typed_listener(event_type, guarded))
    }

    /// Register a handler for all events with typed data via TypedEvent enum
    pub async fn on_typed_event<F>(&self, callback: F) -> EventSubscription
    where
        F: Fn(crate::typed_events::TypedEvent) + Send + Sync + 'static,
    {
        use crate::typed_events::TypedEvent;

        self.events
            .on_any_event(move |event| {
                let mut typed = TypedEvent::from_raw(&event.event_type, event.data);
                match &mut typed {
                    TypedEvent::MessageUpdate(update) => update.old_message = event.cached_message,
                    TypedEvent::MessageDelete(delete) => delete.message = event.cached_message,
                    _ => {}
                }
                callback(typed);
            })
            .await
    }

    // ==================== Connection Management ====================

    /// Disconnect from the gateway
    pub async fn disconnect(&mut self) {
        if let Some(ref mut gateway) = self.gateway {
            gateway.disconnect().await;
        }
        self.gateway = None;
    }

    /// Check if connected to gateway
    pub async fn is_connected(&self) -> bool {
        if let Some(ref gateway) = self.gateway {
            gateway.is_connected().await
        } else {
            false
        }
    }

    /// Get the current connection stage of the gateway
    pub async fn connection_stage(&self) -> crate::types::ConnectionStage {
        if let Some(ref gateway) = self.gateway {
            gateway.stage().await
        } else {
            crate::types::ConnectionStage::Disconnected
        }
    }

    /// Return the round-trip gateway latency measured from the most recent
    /// heartbeat/ACK pair.  Returns `None` until the first ACK is received
    /// or when no gateway connection is active.
    ///
    /// Mirrors serenity's `Context::shard_latency()` / `Shard::latency()`.
    pub async fn latency(&self) -> Option<std::time::Duration> {
        if let Some(ref gateway) = self.gateway {
            gateway.latency().await
        } else {
            None
        }
    }

    /// Join (or move to) a voice channel in a guild via gateway opcode 4.
    ///
    /// Discord responds with a `VOICE_STATE_UPDATE` dispatch event.
    /// Pass `self_mute` / `self_deaf` to set initial mute/deaf state.
    ///
    /// Mirrors serenity's voice `join()` entry point.
    pub async fn join_voice_channel(
        &self,
        guild_id: &crate::types::GuildId,
        channel_id: &crate::types::ChannelId,
        self_mute: bool,
        self_deaf: bool,
    ) -> Result<()> {
        let gateway = self
            .gateway
            .as_ref()
            .ok_or(crate::error::DiscordError::NotInitialized)?;
        gateway
            .send_voice_state_update(guild_id.get(), Some(channel_id.get()), self_mute, self_deaf)
            .await
    }

    /// Leave the current voice channel in a guild via gateway opcode 4.
    ///
    /// Sends a Voice State Update with `channel_id = null`.
    pub async fn leave_voice_channel(&self, guild_id: &crate::types::GuildId) -> Result<()> {
        let gateway = self
            .gateway
            .as_ref()
            .ok_or(crate::error::DiscordError::NotInitialized)?;
        gateway
            .send_voice_state_update(guild_id.get(), None, false, false)
            .await
    }

    /// Reconnect to the gateway (disconnect then init)
    pub async fn reconnect(&mut self) -> Result<()> {
        warn!("Reconnecting to Discord gateway...");
        self.disconnect().await;
        tokio::time::sleep(std::time::Duration::from_secs(1)).await;
        self.init().await
    }

    /// Fetch user data from API (not cached)
    pub async fn fetch_user_data(&self) -> Result<User> {
        self.http.get(crate::route::Route::GetMe).await
    }

    /// Return a snapshot of the current connection state.
    ///
    /// Bundles `stage`, `latency`, and whether a gateway connection is active
    /// into a single struct.  Mirrors serenity's `ShardRunnerInfo`.
    pub async fn connection_info(&self) -> ConnectionInfo {
        match self.gateway.as_ref() {
            Some(gw) => ConnectionInfo {
                stage: gw.stage().await,
                latency: gw.latency().await,
                connected: true,
            },
            None => ConnectionInfo {
                stage: crate::types::ConnectionStage::Disconnected,
                latency: None,
                connected: false,
            },
        }
    }
}

/// A snapshot of the current gateway connection state.
///
/// Returned by [`DiscordUser::connection_info`].  Mirrors serenity's
/// `ShardRunnerInfo` which bundles latency, stage, and connection status.
#[derive(Debug, Clone)]
pub struct ConnectionInfo {
    /// Current connection stage (e.g. Connected, Disconnected, Resuming).
    pub stage: crate::types::ConnectionStage,
    /// Round-trip gateway latency from the most recent heartbeat/ACK pair.
    /// `None` until the first heartbeat ACK is received.
    pub latency: Option<std::time::Duration>,
    /// Whether a gateway connection is currently active.
    pub connected: bool,
}

/// Internal struct for parsing READY event user
#[derive(Debug, serde::Deserialize)]
struct ReadyEventUser {
    id: String,
    username: String,
    #[serde(default)]
    discriminator: String,
    #[serde(default)]
    global_name: Option<String>,
    #[serde(default)]
    avatar: Option<crate::types::ImageHash>,
    #[serde(default)]
    email: Option<String>,
    #[serde(default)]
    verified: bool,
    #[serde(default)]
    mfa_enabled: bool,
    #[serde(default)]
    bot: bool,
}

impl From<ReadyEventUser> for User {
    fn from(ready: ReadyEventUser) -> Self {
        User {
            id: ready.id,
            username: ready.username,
            discriminator: ready.discriminator,
            global_name: ready.global_name,
            avatar: ready.avatar,
            email: ready.email,
            verified: ready.verified,
            mfa_enabled: ready.mfa_enabled,
            bot: ready.bot,
            ..Default::default()
        }
    }
}

/// The listener behind a typed handler: parses the event's data as `T` and
/// calls `callback`, or logs why it did not parse.
fn typed_listener<T, F>(
    event_type: &'static str,
    callback: F,
) -> impl Fn(DispatchEvent) + Send + Sync + 'static
where
    T: serde::de::DeserializeOwned + 'static,
    F: Fn(T) + Send + Sync + 'static,
{
    move |event| match serde_json::from_value::<T>(event.data) {
        Ok(mut typed) => {
            attach_cached_message(&mut typed, event.cached_message);
            callback(typed)
        }
        Err(e) => warn!(
            event_type = event_type,
            error = %e,
            "Failed to deserialize typed event"
        ),
    }
}

/// Hand the message the cache replaced or removed
/// ([`DispatchEvent::cached_message`]) to the typed events that carry it.
fn attach_cached_message(typed: &mut dyn Any, cached: Option<Arc<Message>>) {
    use crate::typed_events::{MessageDeleteEvent, MessageUpdateEvent};

    if let Some(update) = typed.downcast_mut::<MessageUpdateEvent>() {
        update.old_message = cached;
    } else if let Some(delete) = typed.downcast_mut::<MessageDeleteEvent>() {
        delete.message = cached;
    }
}

// ==================== Event Processing Helpers ====================
//
// These functions are extracted from the event processing loop to improve
// readability and maintainability. Each function handles a specific event type.

/// Rewrite a user session's dispatch payload into the bot-style shape that
/// the cache and the typed events expect, before either sees it.
///
/// Only keys are added, so raw listeners still find the original fields.
fn normalize_dispatch(event_type: &str, data: &mut serde_json::Value) {
    match event_type {
        "READY" => {
            if let Some(guilds) = data["guilds"].as_array_mut() {
                for guild in guilds {
                    normalize_gateway_guild(guild);
                }
            }
            hydrate_relationship_users(data);
        }
        "GUILD_CREATE" | "GUILD_UPDATE" => normalize_gateway_guild(data),
        _ => {}
    }
}

/// Flatten a gateway guild into the shape [`Guild`] deserializes.
///
/// A user session (CLIENT_STATE_V2 capability) nests the guild's own fields,
/// such as `name` and `owner_id`, under `properties`; they are copied to the
/// top level, where keys already present win. Channels, and threads, nested
/// in a guild payload carry no `guild_id`, so it is filled in from the
/// guild's id.
fn normalize_gateway_guild(guild: &mut serde_json::Value) {
    let Some(fields) = guild.as_object_mut() else {
        return;
    };
    if let Some(serde_json::Value::Object(properties)) = fields.get("properties").cloned() {
        for (key, value) in properties {
            fields.entry(key).or_insert(value);
        }
    }
    let Some(guild_id) = fields.get("id").cloned() else {
        return;
    };
    for key in ["channels", "threads"] {
        let Some(channels) = fields.get_mut(key).and_then(|c| c.as_array_mut()) else {
            continue;
        };
        for channel in channels.iter_mut().filter_map(|c| c.as_object_mut()) {
            if channel.get("guild_id").is_none_or(|id| id.is_null()) {
                channel.insert("guild_id".to_owned(), guild_id.clone());
            }
        }
    }
}

/// Give each READY relationship its user object back.
///
/// With the DEDUPE_USER_OBJECTS capability, READY lists every user once in
/// `users`, and a relationship carries only `user_id`.
fn hydrate_relationship_users(ready: &mut serde_json::Value) {
    let Some(relationships) = ready.get_mut("relationships") else {
        return;
    };
    let mut relationships = relationships.take();
    if let (Some(users), Some(rels)) = (ready["users"].as_array(), relationships.as_array_mut()) {
        let users_by_id: HashMap<&str, &serde_json::Value> = users
            .iter()
            .filter_map(|u| Some((u["id"].as_str()?, u)))
            .collect();
        for rel in rels.iter_mut().filter_map(|r| r.as_object_mut()) {
            if rel.get("user").is_some_and(|u| u.is_object()) {
                continue;
            }
            let user_id = rel.get("user_id").or_else(|| rel.get("id"));
            if let Some(user) = user_id.and_then(|id| users_by_id.get(id.as_str()?)) {
                rel.insert("user".to_owned(), (*user).clone());
            }
        }
    }
    ready["relationships"] = relationships;
}

/// Handle READY event: populate user data and relationships from the event
/// payload
async fn handle_ready_event(
    data: &serde_json::Value,
    user: &Arc<RwLock<Option<User>>>,
    relationships: &Arc<RwLock<Vec<Relationship>>>,
) {
    // Parse and store user data
    if let Some(user_data) = data.get("user") {
        if let Ok(ready_user) = ReadyEventUser::deserialize(user_data) {
            *user.write().await = Some(ready_user.into());
        }
    }

    // Parse and store relationships. A bot's READY has none, which leaves the
    // list as it is.
    if let Some(rels_data) = data.get("relationships") {
        if let Ok(mut rels) = Vec::<Relationship>::deserialize(rels_data) {
            let mut current = relationships.write().await;
            // READY may still lack a user the REST fetch in init() returned.
            let mut known_users: HashMap<String, User> = current
                .drain(..)
                .filter_map(|r| Some((r.id, r.user?)))
                .collect();
            for rel in rels.iter_mut().filter(|r| r.user.is_none()) {
                rel.user = known_users.remove(&rel.id);
            }
            *current = rels;
        }
    }
}

/// Replace the stored sessions with `list`, READY's `sessions` or a
/// SESSIONS_REPLACE. A list that does not parse leaves them as they are.
async fn store_sessions(list: &serde_json::Value, sessions: &RwLock<Vec<Session>>) {
    if let Ok(list) = Vec::<Session>::deserialize(list) {
        *sessions.write().await = list;
    }
}

/// Handle RELATIONSHIP_ADD event: add or update a relationship in the list
async fn handle_relationship_add(
    data: &serde_json::Value,
    relationships: &Arc<RwLock<Vec<Relationship>>>,
) {
    if let Ok(rel) = Relationship::deserialize(data) {
        let mut rels = relationships.write().await;
        // Update existing relationship or add new one
        if let Some(pos) = rels.iter().position(|r| r.id == rel.id) {
            rels[pos] = rel;
        } else {
            rels.push(rel);
        }
    }
}

/// Handle RELATIONSHIP_REMOVE event: remove a relationship from the list
async fn handle_relationship_remove(
    data: &serde_json::Value,
    relationships: &Arc<RwLock<Vec<Relationship>>>,
) {
    if let Some(id) = data.get("id").and_then(|v| v.as_str()) {
        let mut rels = relationships.write().await;
        rels.retain(|r| r.id != id);
    }
}

/// Builder for creating a DiscordUser with validation
pub struct DiscordUserBuilder {
    token: Option<String>,
    custom_status: Option<UserStatus>,
    max_reconnect_attempts: u32,
    event_buffer_size: usize,
    ratelimit_callback: Option<std::sync::Arc<dyn Fn(crate::client::RatelimitInfo) + Send + Sync>>,
    proxy: Option<String>,
    super_properties_b64: Option<String>,
    timezone: Option<String>,
    ratelimiter_disabled: bool,
    resend_policy: crate::client::ResendPolicy,
    capabilities: u32,
    /// Optional gateway intents bitmask for bot-token connections. See
    /// [`DiscordUser::with_intents`] for semantics.
    intents: Option<u64>,
    gateway_config: Option<GatewayConfig>,
    #[cfg(feature = "cache")]
    cache_settings: crate::cache::CacheSettings,
}

impl Default for DiscordUserBuilder {
    fn default() -> Self {
        Self::new()
    }
}

impl DiscordUserBuilder {
    /// Create a new builder
    pub fn new() -> Self {
        Self {
            token: None,
            custom_status: None,
            max_reconnect_attempts: 5,
            event_buffer_size: 256,
            ratelimit_callback: None,
            proxy: None,
            super_properties_b64: None,
            timezone: None,
            ratelimiter_disabled: false,
            resend_policy: crate::client::ResendPolicy::default(),
            capabilities: 16381,
            intents: None,
            gateway_config: None,
            #[cfg(feature = "cache")]
            cache_settings: crate::cache::CacheSettings::default(),
        }
    }

    /// Configure the in-memory cache behaviour.
    ///
    /// # Example
    /// ```no_run
    /// use discord_user::cache::CacheSettings;
    /// use discord_user::DiscordUserBuilder;
    ///
    /// let user = DiscordUserBuilder::new()
    ///     .token("…")
    ///     .cache_settings(CacheSettings { cache_users: false, max_messages: 50, ..Default::default() })
    ///     .build()?;
    /// # Ok::<(), discord_user::DiscordError>(())
    /// ```
    #[cfg(feature = "cache")]
    pub fn cache_settings(mut self, settings: crate::cache::CacheSettings) -> Self {
        self.cache_settings = settings;
        self
    }

    /// Set the Discord token (required)
    pub fn token(mut self, token: impl Into<String>) -> Self {
        self.token = Some(token.into());
        self
    }

    /// Set the status IDENTIFY sets. See [`DiscordUser::with_status`]; unset,
    /// a user token keeps the account's saved status.
    pub fn status(mut self, status: UserStatus) -> Self {
        self.custom_status = Some(status);
        self
    }

    /// Set maximum reconnection attempts
    pub fn max_reconnect_attempts(mut self, attempts: u32) -> Self {
        self.max_reconnect_attempts = attempts;
        self
    }

    /// Set event broadcast channel buffer size
    pub fn event_buffer_size(mut self, size: usize) -> Self {
        self.event_buffer_size = size;
        self
    }

    /// Set a callback for rate limits
    pub fn ratelimit_callback<F>(mut self, callback: F) -> Self
    where
        F: Fn(crate::client::RatelimitInfo) + Send + Sync + 'static,
    {
        self.ratelimit_callback = Some(std::sync::Arc::new(callback));
        self
    }

    /// Send REST requests, and the fetch of Discord's client build number in
    /// [`DiscordUser::init`], through the HTTP or HTTPS proxy at `url`.
    ///
    /// The gateway WebSocket does not use it: it connects to Discord
    /// directly, so Discord sees this machine's address on the gateway
    /// connection while REST requests come from the proxy's.
    /// [`Self::build`] fails with
    /// [`DiscordError::InvalidRequest`](crate::DiscordError::InvalidRequest)
    /// when `url` is not a valid proxy URL.
    pub fn proxy(mut self, url: impl Into<String>) -> Self {
        self.proxy = Some(url.into());
        self
    }

    /// Send `X-Super-Properties`, the base64 of the client-properties JSON,
    /// with every REST request of a user token. It should match the
    /// `properties` the gateway IDENTIFY sends. Not sent unless set.
    pub fn super_properties(mut self, base64: impl Into<String>) -> Self {
        self.super_properties_b64 = Some(base64.into());
        self
    }

    /// Send `X-Discord-Timezone` (an IANA name such as
    /// `America/Los_Angeles`) with every REST request of a user token. Not
    /// sent unless set.
    pub fn timezone(mut self, timezone: impl Into<String>) -> Self {
        self.timezone = Some(timezone.into());
        self
    }

    /// Disable the ratelimiter (respect API rate limits yourself)
    pub fn ratelimiter_disabled(mut self, disabled: bool) -> Self {
        self.ratelimiter_disabled = disabled;
        self
    }

    /// Choose when a failed REST request may be sent again. See
    /// [`ResendPolicy`](crate::client::ResendPolicy).
    pub fn resend_policy(mut self, policy: crate::client::ResendPolicy) -> Self {
        self.resend_policy = policy;
        self
    }

    /// Set the gateway `intents` bitmask sent in IDENTIFY. See
    /// [`DiscordUser::with_intents`] for how bot and user tokens use it
    /// and the Developer Portal requirements for privileged intents.
    pub fn intents(mut self, intents: u64) -> Self {
        self.intents = Some(intents);
        self
    }

    /// Configure the gateway [`DiscordUser::init`] builds, before it
    /// connects: session, compression, connect timeout, hooks. See
    /// [`DiscordUser::with_gateway_config`].
    pub fn gateway_config(
        mut self,
        configure: impl Fn(Gateway) -> Gateway + Send + Sync + 'static,
    ) -> Self {
        self.gateway_config = Some(Arc::new(configure));
        self
    }

    /// Build the DiscordUser
    pub fn build(self) -> Result<DiscordUser> {
        let token = self.token.ok_or_else(|| {
            crate::error::DiscordError::InvalidRequest("Token is required".into())
        })?;

        // Checked here so a bad URL is an error, not a panic in the client.
        // The URL is left out of the error: it may hold a password.
        if let Some(proxy) = &self.proxy {
            reqwest::Proxy::all(proxy).map_err(|_| {
                crate::error::DiscordError::InvalidRequest(
                    "the proxy URL is not a valid URL".into(),
                )
            })?;
        }

        let mut http = DiscordHttpClient::new(&token, self.proxy, self.ratelimiter_disabled)
            .with_resend_policy(self.resend_policy);
        if let Some(cb) = self.ratelimit_callback {
            http.set_ratelimit_callback(cb);
        }
        http.set_super_properties_b64(self.super_properties_b64);
        http.set_discord_timezone(self.timezone);

        Ok(DiscordUser {
            http,
            gateway: None,
            events: EventEmitter::new(),
            user: Arc::new(RwLock::new(None)),
            relationships: Arc::new(RwLock::new(Vec::new())),
            sessions: Arc::new(RwLock::new(Vec::new())),
            event_receiver: None,
            custom_status: self.custom_status,
            max_reconnect_attempts: self.max_reconnect_attempts,
            event_buffer_size: self.event_buffer_size,
            capabilities: self.capabilities,
            intents: self.intents,
            gateway_config: self.gateway_config,
            #[cfg(feature = "cache")]
            cache: crate::cache::Cache::with_settings(self.cache_settings),
        })
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{json, Value};

    use super::*;

    /// A user session's READY guild: the guild's own fields sit under
    /// `properties` (CLIENT_STATE_V2) and nested channels lack `guild_id`.
    fn user_ready_guild() -> Value {
        json!({
            "id": "g1",
            "data_mode": "full",
            "joined_at": "2024-01-01T00:00:00+00:00",
            "member_count": 3,
            "properties": { "id": "g1", "name": "Guild", "owner_id": "7", "member_count": 99 },
            "channels": [{ "id": "c1", "type": 0 }],
            "threads": [{ "id": "t1", "type": 11, "parent_id": "c1" }],
            "roles": [{ "id": "g1", "name": "@everyone", "permissions": "1024" }]
        })
    }

    #[test]
    fn normalize_lifts_properties_without_overwriting_top_level_keys() {
        let mut guild = user_ready_guild();
        normalize_gateway_guild(&mut guild);
        assert_eq!(guild["name"], "Guild");
        assert_eq!(guild["owner_id"], "7");
        assert_eq!(
            guild["member_count"], 3,
            "a top-level key wins over properties"
        );
        assert_eq!(
            guild["properties"]["name"], "Guild",
            "raw listeners keep properties"
        );
    }

    #[test]
    fn normalize_sets_the_guild_id_of_nested_channels() {
        let mut guild = json!({
            "id": "g1",
            "channels": [{ "id": "c1", "type": 0 }, { "id": "c2", "type": 0, "guild_id": "other" }]
        });
        normalize_gateway_guild(&mut guild);
        assert_eq!(guild["channels"][0]["guild_id"], "g1");
        assert_eq!(guild["channels"][1]["guild_id"], "other");
    }

    #[test]
    fn normalized_guild_create_parses_as_a_typed_event() {
        let mut data = user_ready_guild();
        normalize_dispatch("GUILD_CREATE", &mut data);
        let event: crate::typed_events::GuildCreateEvent =
            serde_json::from_value(data).expect("a normalized guild parses");
        assert_eq!(event.guild.name.as_deref(), Some("Guild"));
        assert_eq!(event.guild.channels[0].guild_id.as_deref(), Some("g1"));
    }

    #[cfg(feature = "cache")]
    #[test]
    fn user_ready_caches_its_guilds() {
        let mut ready = json!({
            "user": { "id": "7", "username": "me" },
            "users": [{ "id": "8", "username": "friend" }],
            "guilds": [user_ready_guild(), { "id": "g2", "unavailable": true }]
        });
        normalize_dispatch("READY", &mut ready);
        let cache = crate::cache::Cache::new();
        cache.update_from_ready(&ready);

        let guild = cache.guild("g1").expect("READY guilds are cached");
        assert_eq!(guild.name.as_deref(), Some("Guild"));
        assert_eq!(guild.owner_id.as_deref(), Some("7"));
        assert_eq!(
            guild.joined_at.as_deref(),
            Some("2024-01-01T00:00:00+00:00")
        );
        assert_eq!(guild.channels[0].guild_id.as_deref(), Some("g1"));
        assert_eq!(
            cache.channel("c1").and_then(|c| c.guild_id).as_deref(),
            Some("g1"),
            "the @everyone overwrite lookup needs the channel's guild id"
        );
        assert!(cache.role("g1").is_some());
        assert_eq!(
            cache.channel("t1").and_then(|t| t.guild_id).as_deref(),
            Some("g1"),
            "a nested thread gets its guild id too"
        );
        assert!(
            cache.guild("g2").is_none(),
            "an unavailable guild is not cached"
        );
        assert!(cache.user("8").is_some());
    }

    #[test]
    fn ready_relationships_get_their_user_from_ready_users() {
        let mut ready = json!({
            "users": [{ "id": "8", "username": "friend" }],
            "relationships": [
                { "id": "8", "type": 1, "user_id": "8" },
                { "id": "9", "type": 2, "user": { "id": "9", "username": "blocked" } }
            ]
        });
        normalize_dispatch("READY", &mut ready);
        let rels: Vec<Relationship> =
            serde_json::from_value(ready["relationships"].clone()).expect("relationships parse");
        assert_eq!(
            rels[0].user.as_ref().map(|u| u.username.as_str()),
            Some("friend")
        );
        assert_eq!(
            rels[1].user.as_ref().map(|u| u.username.as_str()),
            Some("blocked")
        );
    }

    #[tokio::test]
    async fn ready_keeps_known_users_of_relationships_it_sends_without_one() {
        let known: Vec<Relationship> = serde_json::from_value(json!([
            { "id": "8", "type": 1, "user": { "id": "8", "username": "friend" } }
        ]))
        .expect("relationships parse");
        let relationships = Arc::new(RwLock::new(known));
        let user = Arc::new(RwLock::new(None));
        let ready = json!({
            "user": { "id": "7", "username": "me" },
            "relationships": [{ "id": "8", "type": 1, "user_id": "8" }, { "id": "10", "type": 3 }]
        });
        handle_ready_event(&ready, &user, &relationships).await;

        let rels = relationships.read().await;
        assert_eq!(rels.len(), 2, "READY's list replaces the old one");
        assert_eq!(
            rels[0].user.as_ref().map(|u| u.username.as_str()),
            Some("friend")
        );
        assert!(rels[1].user.is_none());
    }

    #[tokio::test]
    async fn bot_ready_leaves_relationships_untouched() {
        let known: Vec<Relationship> =
            serde_json::from_value(json!([{ "id": "8", "type": 1 }])).expect("relationships parse");
        let relationships = Arc::new(RwLock::new(known));
        let user = Arc::new(RwLock::new(None));
        let ready = json!({ "user": { "id": "7", "username": "bot", "bot": true }, "guilds": [] });
        handle_ready_event(&ready, &user, &relationships).await;
        assert_eq!(relationships.read().await.len(), 1);
        assert!(
            user.read().await.as_ref().is_some_and(|u| u.bot),
            "get_user() must report a bot session as a bot"
        );
    }

    #[tokio::test]
    async fn ordered_typed_handlers_run_in_dispatch_order() {
        use crate::typed_events::{MessageCreateEvent, MessageUpdateEvent};

        let client = DiscordUser::new("token");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let created = Arc::clone(&seen);
        let _create = client
            .on_typed_event_ordered("MESSAGE_CREATE", move |e: MessageCreateEvent| {
                created
                    .lock()
                    .expect("test lock")
                    .push(("create", e.message.content));
            })
            .await;
        let updated = Arc::clone(&seen);
        let _update = client
            .on_typed_event_ordered("MESSAGE_UPDATE", move |e: MessageUpdateEvent| {
                updated
                    .lock()
                    .expect("test lock")
                    .push(("update", e.content.unwrap_or_default()));
            })
            .await;
        let message = |content: &str| {
            json!({
                "id": "1", "channel_id": "9", "content": content, "type": 0,
                "timestamp": "2026-01-01T00:00:00+00:00",
                "author": { "id": "7", "username": "a" }
            })
        };
        for (event_type, content) in [
            ("MESSAGE_CREATE", "v1"),
            ("MESSAGE_UPDATE", "v2"),
            ("MESSAGE_UPDATE", "v3"),
        ] {
            client
                .events
                .dispatch(DispatchEvent::new(event_type.to_string(), message(content)))
                .await;
        }
        // Nothing yielded to the runtime, so a handler on its own task would
        // not have run yet.
        let seen: Vec<(&str, String)> = seen.lock().expect("test lock").clone();
        let expected: Vec<(&str, String)> = vec![
            ("create", "v1".to_string()),
            ("update", "v2".to_string()),
            ("update", "v3".to_string()),
        ];
        assert_eq!(seen, expected);
    }

    #[tokio::test]
    async fn sessions_come_from_ready_and_then_sessions_replace() {
        let mut client = DiscordUser::new("token");
        let (tx, rx) = broadcast::channel(8);
        client.event_receiver = Some(rx);
        client.start_event_processing();
        let session = |id: &str, status: &str| json!({ "session_id": id, "status": status, "client_info": { "client": "web" } });
        let statuses_become = |expected: &'static [&'static str]| {
            let client = &client;
            async move {
                for _ in 0..500 {
                    let statuses: Vec<String> = client
                        .current_sessions()
                        .await
                        .into_iter()
                        .map(|s| s.status)
                        .collect();
                    if statuses == expected {
                        return;
                    }
                    tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                }
                panic!("the sessions never became {expected:?}");
            }
        };

        let ready = json!({
            "user": { "id": "7", "username": "me" }, "sessions": [session("s1", "idle")]
        });
        tx.send(DispatchEvent::new("READY".to_string(), ready))
            .expect("the event loop listens");
        statuses_become(&["idle"]).await;
        let replace = json!([session("s1", "dnd"), session("s2", "online")]);
        tx.send(DispatchEvent::new("SESSIONS_REPLACE".to_string(), replace))
            .expect("the event loop listens");
        statuses_become(&["dnd", "online"]).await;
    }

    #[tokio::test]
    async fn a_panicking_ordered_handler_leaves_the_dispatch_going() {
        use crate::typed_events::MessageCreateEvent;

        let client = DiscordUser::new("token");
        let _panics = client
            .on_typed_event_ordered("MESSAGE_CREATE", |e: MessageCreateEvent| {
                if e.message.content == "boom" {
                    panic!("a bug in the caller's handler");
                }
            })
            .await;
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let after = Arc::clone(&seen);
        let _after = client
            .on_typed_event_ordered("MESSAGE_CREATE", move |e: MessageCreateEvent| {
                after.lock().expect("test lock").push(e.message.content);
            })
            .await;
        for content in ["boom", "next"] {
            let message = json!({
                "id": "1", "channel_id": "9", "content": content, "type": 0,
                "timestamp": "2026-01-01T00:00:00+00:00",
                "author": { "id": "7", "username": "a" }
            });
            client
                .events
                .dispatch(DispatchEvent::new("MESSAGE_CREATE".to_string(), message))
                .await;
        }
        let seen: Vec<String> = seen.lock().expect("test lock").clone();
        assert_eq!(seen, ["boom", "next"], "the panic ended neither dispatch");
    }

    #[tokio::test]
    async fn typed_handlers_get_the_message_the_cache_replaced_or_removed() {
        use crate::typed_events::{MessageDeleteEvent, MessageUpdateEvent};

        let client = DiscordUser::new("token");
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let updated = Arc::clone(&seen);
        let _update = client
            .on_typed_event_ordered("MESSAGE_UPDATE", move |e: MessageUpdateEvent| {
                let old = e.old_message.map(|m| m.content.clone());
                updated.lock().expect("test lock").push(old);
            })
            .await;
        let deleted = Arc::clone(&seen);
        let _delete = client
            .on_typed_event_ordered("MESSAGE_DELETE", move |e: MessageDeleteEvent| {
                let gone = e.message.map(|m| m.content.clone());
                deleted.lock().expect("test lock").push(gone);
            })
            .await;
        let message = |content: &str| {
            json!({
                "id": "1", "channel_id": "9", "content": content, "type": 0,
                "timestamp": "2026-01-01T00:00:00+00:00",
                "author": { "id": "7", "username": "a" }
            })
        };
        let cached = |content: &str| Message::deserialize(&message(content)).map(Arc::new).ok();
        let mut update = DispatchEvent::new("MESSAGE_UPDATE".to_string(), message("v2"));
        update.cached_message = cached("v1");
        client.events.dispatch(update).await;
        let mut delete = DispatchEvent::new(
            "MESSAGE_DELETE".to_string(),
            json!({ "id": "1", "channel_id": "9" }),
        );
        delete.cached_message = cached("v2");
        client.events.dispatch(delete).await;

        let seen: Vec<Option<String>> = seen.lock().expect("test lock").clone();
        assert_eq!(seen, [Some("v1".to_string()), Some("v2".to_string())]);
    }
}
