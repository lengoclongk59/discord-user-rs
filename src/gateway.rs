//! Discord WebSocket Gateway connection

use std::{
    mem,
    sync::{Arc, Mutex},
    time::{Duration, Instant},
};

use flate2::{Decompress, FlushDecompress};
use futures::{
    stream::{SplitSink, SplitStream},
    SinkExt, StreamExt,
};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio::{
    net::TcpStream,
    sync::{broadcast, mpsc, RwLock},
};
use tokio_tungstenite::{
    connect_async,
    tungstenite::protocol::{frame::coding::CloseCode, CloseFrame, Message as WsMessage},
    MaybeTlsStream, WebSocketStream,
};
use tracing::{error, info, warn};

/// The future type returned by the asynchronous [`GatewayHooks`] methods.
pub use futures::future::BoxFuture;

pub use self::hooks::{
    default_close_verdict, CloseVerdict, DefaultHooks, GatewayHooks, IdentifyDefaults,
};
pub(crate) use self::machine::is_bot_token;
pub use self::machine::{
    plan_reconnect, ReconnectCause, SessionSnapshot, BACKOFF_MAX, BACKOFF_MIN, FAST_RECONNECT,
    INVALID_SESSION_MAX, INVALID_SESSION_MIN,
};
use self::machine::{Action, GatewayCore};
use self::stream::EventSink;
pub use self::stream::{DisconnectKind, FrameBuffer, GatewayEvent, GatewayEvents, GatewayStatus};
pub use self::subscriptions::GuildSubscription;
use self::subscriptions::{SubscriptionKey, SubscriptionSlot};
use crate::{
    error::{DiscordError, Result},
    events::DispatchEvent,
    types::{ConnectionStage, ReconnectType, UserStatus},
};

mod hooks;
mod machine;
mod stream;
mod subscriptions;

/// Discord's gateway endpoint, with the web client's API version. The generic
/// host lets Discord place each new session; a RESUME goes to READY's
/// `resume_gateway_url` instead.
const GATEWAY_URL: &str = "wss://gateway.discord.gg/?encoding=json&v=9";

/// [`GATEWAY_URL`] with `zlib-stream` transport compression.
const GATEWAY_URL_ZLIB: &str = "wss://gateway.discord.gg/?encoding=json&v=9&compress=zlib-stream";

/// The end of every `zlib-stream` message: the empty stored block that a
/// sync flush writes.
const ZLIB_SYNC_FLUSH_SUFFIX: [u8; 4] = [0x00, 0x00, 0xff, 0xff];

/// How long one connect attempt may take by default: the credential from
/// [`GatewayHooks::token`] and the WebSocket handshake together.
const DEFAULT_CONNECT_TIMEOUT: Duration = Duration::from_secs(15);

/// The longest connect timeout taken, as good as none: `Instant` plus a
/// `Duration::MAX` panics.
const MAX_CONNECT_TIMEOUT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// Gateway capabilities bitfield sent in a user-token IDENTIFY; unrelated to
/// gateway intents. 16381 is the value the official Discord web client has
/// shipped at time of writing; it enables every capability bit the user
/// surface depends on. Bump it if Discord rolls a new client default.
const DEFAULT_CAPABILITIES: u32 = 16381;

/// Default `large_threshold` per Discord spec; valid range is 50–250.
/// Members past this count are treated as "large" guilds and require
/// explicit RequestGuildMembers (opcode 8) calls to fetch.
const DEFAULT_LARGE_THRESHOLD: u16 = 50;

/// Transport compression negotiated for the gateway connection.
///
/// Both kinds work; the default is [`CompressionKind::None`]. On a busy user
/// account [`CompressionKind::Zlib`] cuts inbound gateway traffic about
/// sevenfold, for one inflate context per connection (about 32 KB, plus
/// buffers as large as the largest message). Discord's `zstd-stream` is not
/// supported.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum CompressionKind {
    /// No transport compression: Discord sends text frames. A binary frame (a
    /// payload compressed on its own, which an IDENTIFY with
    /// `"compress": true` asks for) is inflated by itself.
    #[default]
    None,
    /// Negotiates `compress=zlib-stream`: Discord compresses the connection
    /// as one zlib stream and ends each message with a sync flush. Binary
    /// frames are buffered until a message is complete, and inflated with one
    /// context per connection, created anew by every connect and reconnect.
    Zlib,
}

/// Fallback build number used when the live fetch fails.
const CLIENT_BUILD_NUMBER_FALLBACK: u32 = 534982;

/// How long the build-number fetch may take, body included.
const BUILD_NUMBER_FETCH_TIMEOUT: Duration = Duration::from_secs(5);

/// Fetch the Discord client build number from the login page, and cache it
/// once fetched.
///
/// Discord embeds `"BUILD_NUMBER":"<digits>"` in the login page's inline
/// script. Falls back to `CLIENT_BUILD_NUMBER_FALLBACK` on any network or parse
/// error or after `BUILD_NUMBER_FETCH_TIMEOUT`; the fallback is not cached, so
/// a later call tries again. The page is fetched with `http` (a REST
/// client's, so its proxy applies), or with a plain client when `None`.
pub(crate) async fn client_build_number(http: Option<&reqwest::Client>) -> u32 {
    static CACHED: std::sync::OnceLock<u32> = std::sync::OnceLock::new();
    if let Some(&n) = CACHED.get() {
        return n;
    }
    match fetch_build_number_from_discord(http).await {
        Some(n) => {
            info!("Discord client build number: {n}");
            *CACHED.get_or_init(|| n)
        }
        None => {
            warn!(
                "Could not fetch Discord build number, using fallback {CLIENT_BUILD_NUMBER_FALLBACK}"
            );
            CLIENT_BUILD_NUMBER_FALLBACK
        }
    }
}

async fn fetch_build_number_from_discord(http: Option<&reqwest::Client>) -> Option<u32> {
    const LOGIN_PAGE: &str = "https://discord.com/login";
    let response = http
        .cloned()
        .unwrap_or_default()
        .get(LOGIN_PAGE)
        .timeout(BUILD_NUMBER_FETCH_TIMEOUT)
        .send()
        .await;
    let html = response.ok()?.text().await.ok()?;
    let marker = "\"BUILD_NUMBER\":\"";
    let start = html.find(marker)? + marker.len();
    let end = html[start..].find('"')? + start;
    html[start..end].parse().ok()
}

/// The wait after failed attempt `attempt` (from 0) of
/// [`Gateway::connect_with_auto_reconnect`], before jitter: 1 s, doubling up
/// to 60 s.
fn retry_delay(attempt: u32) -> Duration {
    Duration::from_secs(2u64.saturating_pow(attempt).min(60))
}

type WsStream = WebSocketStream<MaybeTlsStream<TcpStream>>;
type WsWriter = SplitSink<WsStream, WsMessage>;
type WsReader = SplitStream<WsStream>;

/// Gateway opcodes
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opcode {
    Dispatch = 0,
    Heartbeat = 1,
    Identify = 2,
    PresenceUpdate = 3,
    VoiceStateUpdate = 4,
    Resume = 6,
    Reconnect = 7,
    RequestGuildMembers = 8,
    InvalidSession = 9,
    Hello = 10,
    HeartbeatAck = 11,
    /// Subscribe one guild's member lists; see [`Gateway::request_lazy_guild`].
    LazyRequest = 14,
    /// Subscribe guilds; see [`Gateway::subscribe_guild`].
    GuildSubscriptionsBulk = 37,
    RequestChannelInfo = 43,
}

impl From<u8> for Opcode {
    fn from(value: u8) -> Self {
        match value {
            0 => Opcode::Dispatch,
            1 => Opcode::Heartbeat,
            2 => Opcode::Identify,
            3 => Opcode::PresenceUpdate,
            4 => Opcode::VoiceStateUpdate,
            6 => Opcode::Resume,
            7 => Opcode::Reconnect,
            8 => Opcode::RequestGuildMembers,
            9 => Opcode::InvalidSession,
            10 => Opcode::Hello,
            11 => Opcode::HeartbeatAck,
            14 => Opcode::LazyRequest,
            37 => Opcode::GuildSubscriptionsBulk,
            43 => Opcode::RequestChannelInfo,
            _ => Opcode::Dispatch,
        }
    }
}

/// Gateway payload structure
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GatewayPayload {
    pub op: u8,
    #[serde(default)]
    pub d: Option<Value>,
    #[serde(default)]
    pub s: Option<u64>,
    #[serde(default)]
    pub t: Option<String>,
}

/// Outcome of a single gateway read-loop iteration. Drives the supervisor's
/// reconnect / give-up decision.
#[derive(Debug)]
enum GatewayLoopOutcome {
    /// Caller requested shutdown — exit the supervisor.
    Shutdown,
    /// The peer sent a close frame; the close policy decides what follows.
    Closed { code: Option<u16>, reason: String },
    /// The connection ended; reconnect. A [`ReconnectCause::Identify`] cause
    /// means Discord told us our session is gone, so the next connection
    /// performs a full IDENTIFY rather than RESUME. `reason` is the socket
    /// error, if any.
    Reconnect {
        cause: ReconnectCause,
        kind: DisconnectKind,
        reason: String,
    },
}

impl GatewayLoopOutcome {
    /// The [`GatewayEvent::Disconnected`] that reports this ending.
    fn disconnected(&self) -> GatewayEvent {
        let (kind, code, reason) = match self {
            Self::Shutdown => (DisconnectKind::Shutdown, None, String::new()),
            Self::Closed { code, reason } => (DisconnectKind::CloseFrame, *code, reason.clone()),
            Self::Reconnect { kind, reason, .. } => (*kind, None, reason.clone()),
        };
        GatewayEvent::Disconnected { kind, code, reason }
    }
}

/// Snapshot of the supervisor's state, read by the public getters.
#[derive(Debug, Default)]
struct Shared {
    stage: ConnectionStage,
    latency: Option<Duration>,
    last_ack: Option<Instant>,
    heartbeat_requests: u64,
    session: Option<SessionSnapshot>,
}

/// Where the supervisor finds the [`Gateway::frames`] sink, if one was asked
/// for.
#[derive(Debug, Default)]
struct EventSlot {
    sink: Option<EventSink>,
    /// `frames()` already handed out its receiver.
    taken: bool,
}

/// Run `f` on the event sink, if [`Gateway::frames`] installed one.
fn with_sink(slot: &Mutex<EventSlot>, f: impl FnOnce(&mut EventSink)) {
    if let Some(sink) = slot.lock().unwrap_or_else(|e| e.into_inner()).sink.as_mut() {
        f(sink);
    }
}

/// End the [`Gateway::frames`] stream, if one is open, with
/// [`GatewayStatus::Stopped`].
async fn finish_stream(slot: &Mutex<EventSlot>, detail: String) {
    let sink = slot.lock().unwrap_or_else(|e| e.into_inner()).sink.take();
    if let Some(sink) = sink {
        sink.finish(Some(detail)).await;
    }
}

/// The presence the caller last asked for. Every IDENTIFY carries it, and a
/// connection that goes live sends it if it has not reached Discord yet.
#[derive(Debug, Default)]
struct PresenceSlot {
    /// The op-3 `d` object.
    presence: Option<Value>,
    /// `presence` has not reached Discord on the current session.
    unsent: bool,
}

fn lock_presence(slot: &Mutex<PresenceSlot>) -> std::sync::MutexGuard<'_, PresenceSlot> {
    // Nothing panics while holding the lock: it only assigns and clones.
    slot.lock().expect("the presence lock is never poisoned")
}

/// Ask `hooks` for the next connection's credential, giving up at `deadline`.
async fn credential(
    hooks: &dyn GatewayHooks,
    configured: &str,
    deadline: tokio::time::Instant,
) -> Result<String> {
    let failed = |why: &str| Err(DiscordError::GatewayConnection(why.to_string()));
    match tokio::time::timeout_at(deadline, hooks.token(configured)).await {
        Ok(Some(token)) => Ok(token),
        Ok(None) => failed("no gateway credential available"),
        Err(_) => failed("no gateway credential within the connect timeout"),
    }
}

/// Open a WebSocket at `url`, giving up at `deadline`.
async fn dial(url: &str, deadline: tokio::time::Instant) -> Result<WsStream> {
    match tokio::time::timeout_at(deadline, connect_async(url)).await {
        Ok(connected) => Ok(connected?.0),
        Err(_) => Err(DiscordError::GatewayConnection(
            "the gateway handshake did not finish within the connect timeout".to_string(),
        )),
    }
}

/// Write `text` to the socket, or fail with
/// [`DiscordError::GatewayConnection`] when none is open.
async fn send_text(writer: &RwLock<Option<WsWriter>>, text: String) -> Result<()> {
    match writer.write().await.as_mut() {
        Some(w) => Ok(w.send(WsMessage::Text(text.into())).await?),
        None => Err(DiscordError::GatewayConnection("not connected".to_string())),
    }
}

/// Gateway connection manager
///
/// The gateway heartbeats on the interval HELLO gives. A heartbeat request
/// (op 1) is answered at once, whatever the schedule, and that beat restarts
/// the schedule: the next one is due a full interval later. No hook changes
/// this. [`Self::latency`], [`Self::heartbeat_requests`] and
/// [`Self::last_ack_age`] report on the heartbeat.
pub struct Gateway {
    token: String,
    custom_status: Option<UserStatus>,
    /// Gateway capabilities bitfield sent in a user-token IDENTIFY. Bot
    /// tokens send none.
    capabilities: u32,
    /// Gateway intents sent in IDENTIFY. See [`Gateway::with_intents`].
    intents: Option<u64>,
    /// `large_threshold` value sent in IDENTIFY (50–250). Discord uses this
    /// to decide whether a guild's full member list is delivered in
    /// GUILD_CREATE or must be requested via opcode 8.
    large_threshold: u16,
    /// Transport compression the gateway URL negotiates.
    compression_kind: CompressionKind,
    /// Optional `[shard_id, shard_count]` array sent in IDENTIFY. Discord requires
    /// sharding once a bot reaches 2 500 guilds and may force-close with code 4011.
    shard: Option<[u32; 2]>,
    /// Base URL override. `None` uses the Discord URL for `compression_kind`.
    url: Option<String>,
    /// Client build number pinned for IDENTIFY. `None` fetches it from
    /// discord.com once per process.
    client_build_number: Option<u32>,
    /// Client for that fetch (a REST client's, so its proxy applies); `None`
    /// uses a plain one.
    build_number_http: Option<reqwest::Client>,
    /// Limit on one connect attempt. See [`Gateway::with_connect_timeout`].
    connect_timeout: Duration,
    /// The session the next connect RESUMEs. See [`Gateway::with_session`].
    session: Option<SessionSnapshot>,
    hooks: Arc<dyn GatewayHooks>,
    writer: Arc<RwLock<Option<WsWriter>>>,
    event_sender: broadcast::Sender<DispatchEvent>,
    shared: Arc<Mutex<Shared>>,
    events: Arc<Mutex<EventSlot>>,
    presence: Arc<Mutex<PresenceSlot>>,
    subscriptions: Arc<Mutex<SubscriptionSlot>>,
    shutdown_tx: Option<mpsc::Sender<()>>,
}

impl Gateway {
    /// Create a new gateway connection. The [`DispatchEvent`] broadcast
    /// holds `event_buffer_size` events, at least 1. A caller that reads only
    /// [`Self::frames`] drops the receiver (`let (gateway, _) = ...`):
    /// dispatches are then not broadcast while nothing subscribes.
    ///
    /// `custom_status` is the status IDENTIFY sets. With `None`, a user
    /// token's IDENTIFY carries no presence, so the session takes the status
    /// saved in the account's settings; a bot token IDENTIFYs as online. A
    /// presence set with [`Self::update_presence`] replaces it in every later
    /// IDENTIFY.
    pub fn new(
        token: String,
        custom_status: Option<UserStatus>,
        event_buffer_size: usize,
    ) -> (Self, broadcast::Receiver<DispatchEvent>) {
        Self::new_with_capabilities(
            token,
            custom_status,
            event_buffer_size,
            DEFAULT_CAPABILITIES,
        )
    }

    /// Create a gateway connection with a custom capabilities bitmask.
    ///
    /// The `capabilities` value is sent as the `capabilities` field of a
    /// user-token IDENTIFY. Capabilities are unrelated to gateway intents. A
    /// bot token (`Bot ` prefix) IDENTIFYs as a bot and sends no
    /// capabilities.
    pub fn new_with_capabilities(
        token: String,
        custom_status: Option<UserStatus>,
        event_buffer_size: usize,
        capabilities: u32,
    ) -> (Self, broadcast::Receiver<DispatchEvent>) {
        // `broadcast::channel` panics on 0.
        let (event_sender, event_receiver) = broadcast::channel(event_buffer_size.max(1));

        (
            Self {
                token,
                custom_status,
                capabilities,
                intents: None,
                large_threshold: DEFAULT_LARGE_THRESHOLD,
                compression_kind: CompressionKind::None,
                shard: None,
                url: None,
                client_build_number: None,
                build_number_http: None,
                connect_timeout: DEFAULT_CONNECT_TIMEOUT,
                session: None,
                hooks: Arc::new(DefaultHooks),
                writer: Arc::new(RwLock::new(None)),
                event_sender,
                shared: Arc::new(Mutex::new(Shared::default())),
                events: Arc::new(Mutex::new(EventSlot::default())),
                presence: Arc::new(Mutex::new(PresenceSlot::default())),
                subscriptions: Arc::default(),
                shutdown_tx: None,
            },
            event_receiver,
        )
    }

    /// Set the gateway intents sent in IDENTIFY.
    ///
    /// A bot token (`Bot ` prefix) always sends intents; when this is unset,
    /// it sends every non-privileged intent. A user token sends intents only
    /// when this is set.
    pub fn with_intents(mut self, intents: u64) -> Self {
        self.intents = Some(intents);
        self
    }

    /// Override the IDENTIFY `large_threshold` (50–250 per Discord docs).
    ///
    /// Values outside the valid range are clamped.
    pub fn with_large_threshold(mut self, large_threshold: u16) -> Self {
        self.large_threshold = large_threshold.clamp(50, 250);
        self
    }

    /// Select the transport compression negotiated by every connect and
    /// reconnect; see [`CompressionKind`]. A URL set with [`Self::with_url`]
    /// replaces the one this picks.
    pub fn with_compression(mut self, kind: CompressionKind) -> Self {
        self.compression_kind = kind;
        self
    }

    /// Configure the IDENTIFY `shard` array as `[shard_id, shard_count]`.
    ///
    /// Discord requires sharding once a bot reaches 2 500 guilds and may
    /// force-close with code 4011 ("sharding required") otherwise.
    pub fn with_shard(mut self, shard_id: u32, shard_count: u32) -> Self {
        self.shard = Some([shard_id, shard_count]);
        self
    }

    /// Connect to `url` instead of Discord's gateway.
    ///
    /// The URL replaces the one [`Self::with_compression`] would pick, query
    /// string included, so it should carry the same `encoding` and `v`
    /// parameters, and `compress=zlib-stream` for transport compression: a
    /// connection inflates binary frames as `zlib-stream` exactly when the
    /// URL it opened asks for it. Intended for tests against a local server
    /// and for proxies.
    ///
    /// A RESUME connects to READY's `resume_gateway_url` instead, as Discord
    /// asks, so a proxy stays in that path only if it rewrites the field. When
    /// a connect to that URL fails, the session RESUMEs through `url`.
    pub fn with_url(mut self, url: impl Into<String>) -> Self {
        self.url = Some(url.into());
        self
    }

    /// Pin the `client_build_number` sent in IDENTIFY.
    ///
    /// Without it, [`Self::connect`] with a user token fetches the number from
    /// `https://discord.com/login` (giving up after 5 s for a fallback
    /// number), and the process caches a fetched number.
    pub fn with_client_build_number(mut self, build_number: u32) -> Self {
        self.client_build_number = Some(build_number);
        self
    }

    /// Fetch the client build number with `http` instead of a plain client.
    /// Unlike a pinned number, a failed fetch is tried again by the next
    /// [`Self::connect`].
    pub(crate) fn with_build_number_http(mut self, http: reqwest::Client) -> Self {
        self.build_number_http = Some(http);
        self
    }

    /// Install caller policy: credentials, the IDENTIFY body, the close
    /// policy and reconnect pacing. See [`GatewayHooks`]; every method left
    /// unimplemented keeps the library's behaviour.
    pub fn with_hooks(mut self, hooks: Arc<dyn GatewayHooks>) -> Self {
        self.hooks = hooks;
        self
    }

    /// Limit each connect attempt to `timeout` (15 s by default): asking
    /// [`GatewayHooks::token`] for the credential and the WebSocket handshake
    /// together. An attempt that runs out of time fails like any other
    /// connect: [`Self::connect`] returns the error, and a reconnect waits
    /// the backoff ladder and tries again. The client build-number fetch of
    /// [`Self::connect`] has its own 5 s limit and does not count. A
    /// `timeout` over a year, such as `Duration::MAX`, means a year: in
    /// effect, no limit.
    pub fn with_connect_timeout(mut self, timeout: Duration) -> Self {
        self.connect_timeout = timeout.min(MAX_CONNECT_TIMEOUT);
        self
    }

    /// RESUME `session` instead of IDENTIFYing on the next
    /// [`Self::connect`], which connects to its resume URL. A process that
    /// stored [`Self::session_snapshot`] before it stopped keeps its session
    /// this way, while Discord still holds it.
    ///
    /// Discord answers a session it no longer holds, or one opened with
    /// another token, with op 9, and the gateway IDENTIFYs as after any
    /// failed RESUME. The snapshot is used until a connect succeeds, and a
    /// connect that fails to open its resume URL makes the next attempt
    /// RESUME through the gateway URL.
    pub fn with_session(mut self, session: SessionSnapshot) -> Self {
        self.session = Some(session);
        self
    }

    /// Open the ordered event stream: every inbound frame, as received, and
    /// every status change.
    ///
    /// The receiver can be taken once; a later call returns `None`. Call it
    /// before [`Self::connect`] to see the first frames. The stream ends with
    /// [`GatewayStatus::Stopped`] when the supervisor exits or `connect()`
    /// fails, and does not carry over to a later `connect()`.
    ///
    /// The supervisor never waits on this stream. With
    /// [`FrameBuffer::Bounded`], events that do not fit are dropped and
    /// reported as [`GatewayEvent::Lagged`]. The [`DispatchEvent`] broadcast
    /// returned by [`Self::new`] is unaffected; drop its receiver if only
    /// this stream is read.
    pub fn frames(&self, buffer: FrameBuffer) -> Option<GatewayEvents> {
        let mut slot = self.events.lock().unwrap_or_else(|e| e.into_inner());
        if slot.taken {
            return None;
        }
        let (sink, events) = EventSink::channel(buffer);
        slot.sink = Some(sink);
        slot.taken = true;
        Some(events)
    }

    /// The library's IDENTIFY settings, as configured on this gateway.
    pub fn identify_defaults(&self) -> IdentifyDefaults {
        IdentifyDefaults {
            custom_status: self.custom_status,
            capabilities: self.capabilities,
            intents: self.intents,
            large_threshold: self.large_threshold,
            shard: self.shard,
            client_build_number: self.client_build_number,
        }
    }

    /// Return the gateway URL for the configured override or compression.
    fn gateway_url(&self) -> &str {
        if let Some(url) = &self.url {
            return url;
        }
        match self.compression_kind {
            CompressionKind::Zlib => GATEWAY_URL_ZLIB,
            CompressionKind::None => GATEWAY_URL,
        }
    }

    /// Get event sender for subscribing
    pub fn event_sender(&self) -> broadcast::Sender<DispatchEvent> {
        self.event_sender.clone()
    }

    fn shared(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.shared.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Connect to the gateway and spawn the supervisor that keeps the
    /// connection alive.
    ///
    /// Returns once the WebSocket is open; IDENTIFY happens in the background
    /// after Discord's HELLO. The supervisor reconnects on its own and exits
    /// only on [`Self::disconnect`] or when the close policy says stop (by
    /// default 4004 auth failure, 4014 disallowed intents, etc.).
    ///
    /// A supervisor already running is stopped first.
    ///
    /// # Errors
    ///
    /// The attempt is made once. The supervisor, which retries failed
    /// connects, starts only once the socket is open, so on failure none
    /// runs: the stage is [`ConnectionStage::Disconnected`], the
    /// [`Self::frames`] stream ends, and retrying is up to the caller, for
    /// instance through [`Self::connect_with_auto_reconnect`]. Fails with:
    ///
    /// - [`DiscordError::GatewayConnection`] when [`GatewayHooks::token`] has
    ///   no credential, or when the credential and the WebSocket handshake
    ///   together take longer than the connect timeout
    ///   ([`Self::with_connect_timeout`], 15 s by default);
    /// - [`DiscordError::WebSocket`] when the connection or the WebSocket
    ///   handshake fails.
    pub async fn connect(&mut self) -> Result<()> {
        let opened = self.open().await;
        if let Err(e) = &opened {
            self.stop_after_failed_connect(e).await;
        }
        opened
    }

    /// One connect attempt: [`Self::connect`] without the failure report.
    async fn open(&mut self) -> Result<()> {
        self.stop_supervisor().await;
        with_sink(&self.events, |sink| {
            sink.status(GatewayStatus::Connecting, None)
        });
        let deadline = tokio::time::Instant::now() + self.connect_timeout;
        let token = credential(self.hooks.as_ref(), &self.token, deadline).await?;
        let mut identify = self.identify_defaults();
        // Fetched now: at IDENTIFY the supervisor would stop reading frames,
        // heartbeating and watching for shutdown while it waits.
        let fetch_started = tokio::time::Instant::now();
        if identify.client_build_number.is_none() && !is_bot_token(&token) {
            let http = self.build_number_http.as_ref();
            identify.client_build_number = Some(client_build_number(http).await);
        }
        // The fetch has a limit of its own and leaves the connect budget alone.
        let deadline = deadline + fetch_started.elapsed();
        let mut core = GatewayCore::new(self.gateway_url().to_string(), token);
        if let Some(session) = self.session.clone() {
            core.seed(session);
        }
        core.connecting();
        {
            let mut shared = self.shared();
            shared.stage = core.stage();
            shared.session = core.session();
        }

        let ws_stream = match dial(core.connect_url(), deadline).await {
            Ok(ws_stream) => ws_stream,
            Err(e) => {
                // As on a reconnect, the next attempt RESUMEs through the
                // gateway URL.
                if let Some(session) = &mut self.session {
                    session.resume_url = None;
                }
                return Err(e);
            }
        };
        let (writer, reader) = ws_stream.split();
        *self.writer.write().await = Some(writer);
        core.opened(Instant::now());

        let (shutdown_tx, shutdown_rx) = mpsc::channel(1);
        self.shutdown_tx = Some(shutdown_tx);

        let supervisor = Supervisor {
            core,
            configured_token: self.token.clone(),
            hooks: Arc::clone(&self.hooks),
            identify,
            connect_timeout: self.connect_timeout,
            writer: Arc::clone(&self.writer),
            event_sender: self.event_sender.clone(),
            warned_no_receivers: false,
            shared: Arc::clone(&self.shared),
            events: Arc::clone(&self.events),
            presence: Arc::clone(&self.presence),
            subscriptions: Arc::clone(&self.subscriptions),
        };
        tokio::spawn(supervisor.run(reader, shutdown_rx));
        // The supervisor holds the session now.
        self.session = None;

        Ok(())
    }

    /// Report a connect that started no supervisor the way a stopped
    /// supervisor reports itself.
    async fn stop_after_failed_connect(&mut self, error: &DiscordError) {
        self.shared().stage = ConnectionStage::Disconnected;
        finish_stream(&self.events, error.to_string()).await;
    }

    /// Stop the running supervisor, if any, close its socket and detach
    /// from it. It may be inside a connect and exit later, so the gateway
    /// takes fresh state instead of sharing what that supervisor still
    /// writes; the supervisor ends the frames stream it was started with.
    async fn stop_supervisor(&mut self) {
        let Some(tx) = self.shutdown_tx.take() else {
            return;
        };
        let _ = tx.send(()).await;
        let writer = mem::take(&mut self.writer);
        self.shared = Arc::default();
        let taken = self.events.lock().unwrap_or_else(|e| e.into_inner()).taken;
        self.events = Arc::new(Mutex::new(EventSlot { sink: None, taken }));
        let kept = subscriptions::lock(&self.subscriptions).carried_over();
        self.subscriptions = Arc::new(Mutex::new(kept));
        // Closed here too: a supervisor busy in a slow `GatewayHooks::identify`
        // sees the shutdown only afterwards, and would IDENTIFY on it first.
        let open = writer.write().await.take();
        if let Some(mut w) = open {
            let _ = w.close().await;
        }
    }

    /// Connect to the gateway with automatic reconnection and exponential
    /// backoff
    ///
    /// Repeats [`Self::connect`] until it succeeds, each attempt within the
    /// connect timeout.
    ///
    /// # Arguments
    /// * `max_retries` - Maximum number of connection attempts before giving up
    ///
    /// # Returns
    /// * `Ok(())` - Successfully connected
    /// * `Err(...)` - Failed to connect after max_retries attempts
    ///
    /// # Backoff Strategy
    /// - Base delay: 1 second
    /// - Maximum delay: 60 seconds
    /// - Exponential multiplier: 2x after each failure
    /// - Added jitter: random 0-500ms to prevent thundering herd
    pub async fn connect_with_auto_reconnect(&mut self, max_retries: u32) -> Result<()> {
        for attempt in 0..max_retries {
            match self.open().await {
                Ok(_) => {
                    info!("Gateway connected successfully on attempt {}", attempt + 1);
                    return Ok(());
                }
                Err(e) => {
                    if attempt + 1 >= max_retries {
                        error!(error = %e, max_retries = max_retries, "Failed to connect, giving up");
                        self.stop_after_failed_connect(&e).await;
                        return Err(e);
                    }

                    // Add jitter (0-500ms) to prevent thundering herd
                    let jitter_ms = rand::random::<u64>() % 500;
                    let total_delay = retry_delay(attempt) + Duration::from_millis(jitter_ms);

                    warn!(
                        "Connection attempt {} failed: {}. Retrying in {:?}",
                        attempt + 1,
                        e,
                        total_delay
                    );

                    tokio::time::sleep(total_delay).await;
                }
            }
        }

        Err(crate::error::DiscordError::MaxRetriesExceeded)
    }

    /// Send a Voice State Update (opcode 4) to join, move, or leave a voice
    /// channel.
    ///
    /// Pass `channel_id = None` to disconnect from any voice channel in the
    /// guild. Pass `self_mute = true` / `self_deaf = true` to mute/deafen
    /// yourself locally.
    ///
    /// Mirrors serenity's `VoiceGatewayManager::join()`; Discord responds with
    /// a `VOICE_STATE_UPDATE` dispatch event containing the assigned session.
    ///
    /// Like every sender but [`Self::update_presence`], fails with
    /// [`DiscordError::GatewayConnection`] while no connection is open
    /// (before `connect()`, while reconnecting, after `disconnect()`).
    pub async fn send_voice_state_update(
        &self,
        guild_id: u64,
        channel_id: Option<u64>,
        self_mute: bool,
        self_deaf: bool,
    ) -> Result<()> {
        let payload = json!({
            "op": Opcode::VoiceStateUpdate as u8,
            "d": {
                "guild_id": guild_id.to_string(),
                "channel_id": channel_id.map(|id| id.to_string()),
                "self_mute": self_mute,
                "self_deaf": self_deaf,
            }
        });
        self.send_frame(payload.to_string()).await
    }

    /// Set the status with no activity. See [`Self::update_presence`].
    pub async fn send_presence(&self, status: UserStatus) -> Result<()> {
        self.update_presence(json!({
            "status": status.as_str(),
            "since": 0,
            "activities": [],
            "afk": false
        }))
        .await
    }

    /// Set the presence: the op-3 `d` object (`status`, `since`, `activities`,
    /// `afk`).
    ///
    /// The gateway keeps it until the next call. Every IDENTIFY carries it,
    /// replacing any presence a custom [`GatewayHooks::identify`] puts there,
    /// so a reconnect that starts a new session does not fall back to the
    /// configured status. While the connection is live it is sent at once;
    /// otherwise it goes out as soon as the connection is live again, since
    /// an op 3 sent before IDENTIFY makes Discord close the socket (4003).
    ///
    /// # Errors
    /// [`DiscordError::NotInitialized`](crate::DiscordError::NotInitialized)
    /// before [`Self::connect`], after [`Self::disconnect`] or once the
    /// connection stopped for good;
    /// [`DiscordError::InvalidRequest`](crate::DiscordError::InvalidRequest)
    /// when `presence` is not an object with a string `status` (or is a whole
    /// op-3 frame);
    /// [`DiscordError::WebSocket`](crate::DiscordError::WebSocket) when
    /// sending fails.
    pub async fn update_presence(&self, presence: Value) -> Result<()> {
        // A supervisor that stopped (shutdown or a fatal close) dropped the
        // receiving end, so nothing would ever send the presence.
        if self.shutdown_tx.as_ref().is_none_or(|tx| tx.is_closed()) {
            return Err(crate::error::DiscordError::NotInitialized);
        }
        // Every IDENTIFY carries it, so a malformed one would fail them all.
        if !presence["status"].is_string() || presence.get("op").is_some() {
            return Err(crate::error::DiscordError::InvalidRequest(
                "a presence is the op-3 `d` object, with a string `status`".to_string(),
            ));
        }
        {
            let mut slot = lock_presence(&self.presence);
            slot.presence = Some(presence);
            slot.unsent = true;
        }
        // The writer lock orders this with the supervisor's flush, so the
        // presence sent last is the newest one.
        let mut writer = self.writer.write().await;
        // Read after recording it: the supervisor publishes the live stage
        // before it flushes, so one of the two sends it.
        if self.shared().stage != ConnectionStage::Connected {
            return Ok(());
        }
        let Some(w) = writer.as_mut() else {
            return Ok(());
        };
        let newest = {
            let slot = lock_presence(&self.presence);
            if !slot.unsent {
                return Ok(());
            }
            slot.presence.clone()
        };
        let Some(newest) = newest else {
            return Ok(());
        };
        let frame = json!({ "op": 3, "d": newest });
        w.send(WsMessage::Text(frame.to_string().into())).await?;
        subscriptions::lock(&self.subscriptions).other_frame_written(Instant::now());
        let mut slot = lock_presence(&self.presence);
        if slot.presence.as_ref() == frame.get("d") {
            slot.unsent = false;
        }
        Ok(())
    }

    /// Send a Request Guild Members (opcode 8) payload.
    ///
    /// Mirrors Discord's documented op-8 shape:
    /// ```json
    /// { "guild_id": "...", "query": "ab", "limit": 0,
    ///   "presences": false, "user_ids": ["..."], "nonce": "..." }
    /// ```
    /// Pass `query = None` to use `user_ids` instead, or `query = Some("")`
    /// with `limit = 0` to request the full member list (subject to Discord's
    /// large-guild rules).
    ///
    /// All optional fields are omitted from the JSON when `None` so we don't
    /// trip Discord's strict payload validator with stray nulls.
    pub async fn request_guild_members(
        &self,
        guild_id: u64,
        query: Option<&str>,
        limit: u32,
        presences: Option<bool>,
        user_ids: Option<&[u64]>,
        nonce: Option<&str>,
    ) -> Result<()> {
        let mut d = serde_json::Map::new();
        d.insert("guild_id".to_string(), Value::from(guild_id.to_string()));
        if let Some(q) = query {
            d.insert("query".to_string(), Value::from(q));
        }
        d.insert("limit".to_string(), Value::from(limit));
        if let Some(p) = presences {
            d.insert("presences".to_string(), Value::from(p));
        }
        if let Some(ids) = user_ids {
            let arr: Vec<Value> = ids.iter().map(|id| Value::from(id.to_string())).collect();
            d.insert("user_ids".to_string(), Value::from(arr));
        }
        if let Some(n) = nonce {
            d.insert("nonce".to_string(), Value::from(n));
        }

        let payload = json!({
            "op": Opcode::RequestGuildMembers as u8,
            "d": Value::Object(d),
        });
        self.send_frame(payload.to_string()).await
    }

    /// Send a Request Soundboard Sounds (opcode 31) payload.
    ///
    /// Discord's docs define the payload as `{ "guild_ids": ["..."] }`
    /// (snowflakes serialised as strings). Discord replies with one
    /// `SOUNDBOARD_SOUNDS` dispatch per guild.
    pub async fn request_soundboard_sounds(&self, guild_ids: &[u64]) -> Result<()> {
        let ids: Vec<Value> = guild_ids
            .iter()
            .map(|id| Value::from(id.to_string()))
            .collect();
        let payload = json!({
            "op": 31,
            "d": { "guild_ids": ids }
        });
        self.send_frame(payload.to_string()).await
    }

    /// Send a Request Channel Info (opcode 43) payload.
    ///
    /// Discord uses this to request channel-info push events. Payload shape:
    /// ```json
    /// { "guild_id": "...", "channel_ids": ["..."] }
    /// ```
    pub async fn request_channel_info(&self, guild_id: u64, channel_ids: &[u64]) -> Result<()> {
        let ids: Vec<Value> = channel_ids
            .iter()
            .map(|id| Value::from(id.to_string()))
            .collect();
        let payload = json!({
            "op": 43,
            "d": {
                "guild_id": guild_id.to_string(),
                "channel_ids": ids,
            }
        });
        self.send_frame(payload.to_string()).await
    }

    /// Subscribe to `guild_id` with op 37 (guild subscriptions bulk), the
    /// opcode the web client uses: typing, threads, activities, member-list
    /// ranges and thread member lists, as `subscription` asks. See
    /// [`GuildSubscription`] for what each field brings. `typing`, `threads`
    /// and `activities` always go out, the shape Discord was seen to accept;
    /// the other fields go out only when set, under the web client's names,
    /// and were not seen live.
    ///
    /// The gateway keeps the subscription, replacing the guild's earlier op
    /// 37 one, and sends it again after every READY, since a new session
    /// holds none; a RESUME keeps what the session had.
    ///
    /// A 4002 (decode error) close names no frame, so subscriptions go out
    /// one at a time, 1.5 s apart and 1.5 s after any other frame of the
    /// caller's (a presence, `send_raw`, ...): this call waits its turn.
    /// When the connection closes with 4002 within 1.5 s of writing this
    /// one, with no frame of the caller's after it, the gateway drops it and
    /// reports [`GatewayEvent::SubscriptionDropped`], so it is not sent into
    /// the same close again. [`Self::remove_guild_subscription`] forgets it.
    ///
    /// # Errors
    /// [`DiscordError::InvalidRequest`] when `subscription` breaks a limit
    /// Discord closes the connection over (see [`GuildSubscription`]); it is
    /// not kept. [`DiscordError::GatewayConnection`] when the frame was not
    /// written to a live connection (before READY or RESUMED, while
    /// reconnecting, after `disconnect()`): it is kept, and goes out once
    /// the connection is live. [`DiscordError::WebSocket`] when writing
    /// fails; it is kept the same way.
    pub async fn subscribe_guild(
        &self,
        guild_id: u64,
        subscription: &GuildSubscription,
    ) -> Result<()> {
        subscription.validate()?;
        let key = SubscriptionKey {
            guild_id,
            op: Opcode::GuildSubscriptionsBulk as u8,
        };
        self.subscribe(key, subscription.bulk_frame(guild_id)).await
    }

    /// Subscribe to `guild_id`'s member lists with op 14 (lazy guild
    /// request): the channels' member-list ranges and the thread member
    /// lists of `subscription`, with its typing, threads and activities
    /// flags. The frame is the guild's whole member-list subscription: a
    /// channel it leaves out stops getting updates (its list gets an
    /// `INVALIDATE` op).
    ///
    /// Kept and sent again like [`Self::subscribe_guild`], as the guild's op
    /// 14 subscription, beside its op 37 one.
    ///
    /// # Errors
    /// As [`Self::subscribe_guild`], and
    /// [`DiscordError::InvalidRequest`] when `member_updates` is set, which
    /// op 14 does not carry.
    pub async fn request_lazy_guild(
        &self,
        guild_id: u64,
        subscription: &GuildSubscription,
    ) -> Result<()> {
        subscription.validate()?;
        if subscription.member_updates {
            return Err(DiscordError::InvalidRequest(
                "op 14 has no member_updates; send it with subscribe_guild".to_string(),
            ));
        }
        let key = SubscriptionKey {
            guild_id,
            op: Opcode::LazyRequest as u8,
        };
        self.subscribe(key, subscription.lazy_frame(guild_id)).await
    }

    /// Forget `guild_id`'s subscriptions, op 37 and op 14, so that no later
    /// session sends them. Returns whether there was one. The current
    /// session keeps what it was sent: to stop it now, first send a
    /// [`GuildSubscription`] with nothing set.
    pub fn remove_guild_subscription(&self, guild_id: u64) -> bool {
        subscriptions::lock(&self.subscriptions).remove_guild(guild_id)
    }

    /// Keep `frame` as the subscription `key` and send it once the
    /// connection is live and the subscriptions ahead of it are out.
    async fn subscribe(&self, key: SubscriptionKey, frame: String) -> Result<()> {
        subscriptions::lock(&self.subscriptions).insert(key, frame);
        loop {
            // Read after keeping it: the supervisor publishes the live stage
            // before it flushes, so one of the two sends it.
            if self.shared().stage != ConnectionStage::Connected {
                return Err(DiscordError::GatewayConnection(
                    "the connection is not live; the subscription goes out once it is".to_string(),
                ));
            }
            subscriptions::flush(&self.writer, &self.subscriptions).await?;
            let send_at = {
                let slot = subscriptions::lock(&self.subscriptions);
                if !slot.is_unsent(key) {
                    return Ok(());
                }
                slot.next_send_at(Instant::now())
            };
            if let Some(at) = send_at {
                tokio::time::sleep_until(at.into()).await;
            }
        }
    }

    /// Send raw JSON payload. Nothing keeps it: a subscription sent this way
    /// is gone with the session, unlike one from [`Self::subscribe_guild`].
    pub async fn send_raw(&self, payload: Value) -> Result<()> {
        self.send_frame(payload.to_string()).await
    }

    /// Write a frame the caller asked for, which clears the blame of a 4002
    /// from the subscription written before it.
    async fn send_frame(&self, text: String) -> Result<()> {
        send_text(&self.writer, text).await?;
        subscriptions::lock(&self.subscriptions).other_frame_written(Instant::now());
        Ok(())
    }

    /// Whether a socket is open. False while the supervisor waits to
    /// reconnect.
    pub async fn is_connected(&self) -> bool {
        self.writer.read().await.is_some()
    }

    /// Disconnect from gateway
    pub async fn disconnect(&mut self) {
        self.stop_supervisor().await;
    }

    /// Get current connection stage
    pub async fn stage(&self) -> ConnectionStage {
        self.shared().stage
    }

    /// Return the round-trip gateway latency measured from the most recent
    /// heartbeat/ACK pair.  Returns `None` until the first ACK is received.
    ///
    /// Mirrors serenity's `Shard::latency()`.
    pub async fn latency(&self) -> Option<Duration> {
        self.shared().latency
    }

    /// How many heartbeat requests (op 1) Discord sent since
    /// [`Self::connect`], over every connection. Each was answered at once.
    /// In a recording, 28 of 34 closes with code 1000 came within 30 s of a
    /// request, with the last ACK 55 s to 12 min old: requests together with
    /// a [`Self::last_ack_age`] past the heartbeat interval warn of a
    /// closing connection.
    pub fn heartbeat_requests(&self) -> u64 {
        self.shared().heartbeat_requests
    }

    /// How long ago Discord last acknowledged a heartbeat (op 11), on any
    /// connection since [`Self::connect`]; `None` before the first ACK. It
    /// stays under one heartbeat interval (about 41 s) on a healthy
    /// connection.
    pub fn last_ack_age(&self) -> Option<Duration> {
        self.shared().last_ack.map(|at| at.elapsed())
    }

    /// Return whether the next reconnection should attempt a RESUME or a full
    /// REIDENTIFY.  Mirrors serenity's `reconnection_type()`.
    ///
    /// Returns `Resume` when a `session_id` is cached from the last READY
    /// event, `Reidentify` otherwise.
    pub async fn reconnection_type(&self) -> ReconnectType {
        if self.shared().session.is_some() {
            ReconnectType::Resume
        } else {
            ReconnectType::Reidentify
        }
    }

    /// The session the running supervisor would RESUME, with the last
    /// sequence received, for [`Self::with_session`] in a later process.
    ///
    /// `None` until READY opens a session (or [`Self::with_session`] gives
    /// one to `connect()`), once Discord ends it, and after
    /// [`Self::disconnect`] or another [`Self::connect`], which forget it, so
    /// read it before those. A RESUME replays what followed `seq`, so the
    /// later it is read, the less is replayed.
    pub fn session_snapshot(&self) -> Option<SessionSnapshot> {
        self.shared().session.clone()
    }
}

/// The task that owns the socket's read half and the [`GatewayCore`].
///
/// It reads frames, wakes at the core's deadlines, carries out the core's
/// actions, and reconnects when a connection ends.
struct Supervisor {
    core: GatewayCore,
    /// The token the gateway was built with, handed to [`GatewayHooks::token`].
    configured_token: String,
    hooks: Arc<dyn GatewayHooks>,
    identify: IdentifyDefaults,
    connect_timeout: Duration,
    writer: Arc<RwLock<Option<WsWriter>>>,
    event_sender: broadcast::Sender<DispatchEvent>,
    /// A dispatch already found no receiver, and said so.
    warned_no_receivers: bool,
    shared: Arc<Mutex<Shared>>,
    events: Arc<Mutex<EventSlot>>,
    presence: Arc<Mutex<PresenceSlot>>,
    subscriptions: Arc<Mutex<SubscriptionSlot>>,
}

impl Supervisor {
    /// Run until shutdown or until the close policy says stop.
    async fn run(mut self, initial_reader: WsReader, mut shutdown_rx: mpsc::Receiver<()>) {
        // The first iteration uses the reader from the initial connect();
        // subsequent iterations re-establish the WebSocket here.
        let mut current_reader: Option<WsReader> = Some(initial_reader);
        // Why the last connection ended, for the next Connecting status.
        let mut last_cause: Option<ReconnectCause> = None;
        let stop_detail: String;

        'supervisor: loop {
            // ── 1. Acquire a reader: initial, or a reconnect ──
            let mut reader = match current_reader.take() {
                Some(r) => r,
                None => {
                    info!("Reconnecting to Discord gateway…");
                    self.core.connecting();
                    self.publish();
                    let detail = last_cause.map(|cause| format!("{cause:?}"));
                    self.status(GatewayStatus::Connecting, detail);

                    let connected = tokio::select! {
                        _ = shutdown_rx.recv() => {
                            stop_detail = "shutdown".to_string();
                            break 'supervisor;
                        }
                        connected = self.open_socket() => connected,
                    };
                    match connected {
                        Ok(ws_stream) => {
                            let (w, r) = ws_stream.split();
                            *self.writer.write().await = Some(w);
                            info!("Gateway reconnected successfully");
                            self.core.opened(Instant::now());
                            r
                        }
                        Err(e) => {
                            // tokio-tungstenite's connect errors name no URL,
                            // and a credential error names no token.
                            self.emit(GatewayEvent::Disconnected {
                                kind: DisconnectKind::ConnectFailed,
                                code: None,
                                reason: e.to_string(),
                            });
                            let wait = self.reconnect_delay(ReconnectCause::Failure);
                            error!(error = %e, ?wait, "Gateway reconnect failed; waiting before retry");
                            tokio::select! {
                                _ = shutdown_rx.recv() => {
                                    stop_detail = "shutdown".to_string();
                                    break 'supervisor;
                                }
                                _ = tokio::time::sleep(wait) => {}
                            }
                            continue 'supervisor;
                        }
                    }
                }
            };

            // ── 2. Read until the connection ends ──
            let outcome = self.read_connection(&mut reader, &mut shutdown_rx).await;
            self.emit(outcome.disconnected());

            // ── 3. Decide what to do next ──
            let cause = match outcome {
                GatewayLoopOutcome::Shutdown => {
                    stop_detail = "shutdown".to_string();
                    break 'supervisor;
                }
                GatewayLoopOutcome::Closed { code, reason } => {
                    if code == Some(4002) {
                        self.drop_rejected_subscription();
                    }
                    if code == Some(4004) {
                        self.hooks.invalidate();
                        self.status(
                            GatewayStatus::AuthFailed,
                            Some(format!("close 4004: {reason}")),
                        );
                    }
                    match self.hooks.on_close(code, &reason) {
                        CloseVerdict::Resume => ReconnectCause::Resume,
                        CloseVerdict::Identify => ReconnectCause::Identify,
                        CloseVerdict::Retry => ReconnectCause::Failure,
                        CloseVerdict::Stop(why) => {
                            error!(close_code = ?code, reason = %why, "Gateway closed; not reconnecting");
                            stop_detail = why;
                            break 'supervisor;
                        }
                    }
                }
                GatewayLoopOutcome::Reconnect { cause, .. } => cause,
            };
            last_cause = Some(cause);
            // Close the socket now, not when the backoff ends, so that
            // `is_connected()` turns false and senders fail instead of writing
            // into it. Discord ends the session on 1000 and 1001 only.
            if let Some(mut w) = self.writer.write().await.take() {
                let close = CloseFrame {
                    code: CloseCode::from(4000),
                    reason: "reconnecting".into(),
                };
                let _ = w.send(WsMessage::Close(Some(close))).await;
            }
            drop(reader);
            // A presence written to this socket may have died with it, and a
            // RESUME carries none: send it again once the next one is live.
            // Marked after the writer is gone, so an `update_presence` that
            // wrote to this socket cannot clear the mark.
            {
                let mut slot = lock_presence(&self.presence);
                slot.unsent = slot.presence.is_some();
            }
            // shortcut: a subscription written just before the socket died
            // may not have arrived, and a RESUME does not send it again; mark
            // it unsent here if that shows up.
            subscriptions::lock(&self.subscriptions).connection_ended();
            self.core.connection_lost(cause == ReconnectCause::Identify);
            self.publish();

            // Every cause advances the backoff ladder; only a connection that
            // has proven stable resets it (see `plan_reconnect`).
            let wait = self.reconnect_delay(cause);
            info!(?cause, ?wait, "Gateway connection ended; reconnecting");
            tokio::select! {
                _ = shutdown_rx.recv() => {
                    stop_detail = "shutdown".to_string();
                    break 'supervisor;
                }
                _ = tokio::time::sleep(wait) => {}
            }
            // current_reader stays None — the loop reconnects.
        }

        // Also reached from a reconnect that never opened a socket.
        self.core.connection_lost(false);
        // Nothing will write to this socket again, and `is_connected()` reads
        // the writer, so clear it before reporting the stop.
        if let Some(mut w) = self.writer.write().await.take() {
            let _ = w.close().await;
        }
        self.publish();
        finish_stream(&self.events, stop_detail).await;
        info!("Gateway supervisor task exiting");
    }

    /// Ask for the credential and open the next connection's socket, within
    /// the connect timeout.
    async fn open_socket(&mut self) -> Result<WsStream> {
        let deadline = tokio::time::Instant::now() + self.connect_timeout;
        let token = credential(self.hooks.as_ref(), &self.configured_token, deadline).await?;
        self.core.set_token(token);
        let opened = dial(self.core.connect_url(), deadline).await;
        if opened.is_err() {
            self.core.connect_failed();
        }
        opened
    }

    /// Read one connection until it ends, running the core's actions.
    async fn read_connection(
        &mut self,
        reader: &mut WsReader,
        shutdown_rx: &mut mpsc::Receiver<()>,
    ) -> GatewayLoopOutcome {
        // Every connection starts a new zlib stream, the RESUME host's too.
        let mut zlib_stream = negotiates_zlib_stream(self.core.connect_url()).then(ZlibStream::new);
        loop {
            // A subscription waiting out the gap after the last one wakes
            // the loop too.
            let deadline = [self.core.next_deadline(), self.subscription_deadline()]
                .into_iter()
                .flatten()
                .min();
            let wake = async {
                match deadline {
                    Some(at) => tokio::time::sleep_until(at.into()).await,
                    None => std::future::pending().await,
                }
            };

            let ended = tokio::select! {
                _ = shutdown_rx.recv() => {
                    info!("Gateway shutdown requested");
                    Some(GatewayLoopOutcome::Shutdown)
                }
                msg = reader.next() => match msg {
                    Some(Ok(WsMessage::Text(text))) => {
                        let actions = self.core.frame(text.as_str(), Instant::now(), rand::random());
                        self.run_actions(actions, Some(text.as_str())).await
                    }
                    Some(Ok(WsMessage::Binary(bytes))) => match zlib_stream.as_mut() {
                        Some(stream) => match stream.push(&bytes) {
                            Ok(Some(text)) => {
                                let actions = self.core.frame(text, Instant::now(), rand::random());
                                self.run_actions(actions, Some(text)).await
                            }
                            Ok(None) => None,
                            Err(e) => {
                                // Every later message depends on the context
                                // that failed, so the connection is useless.
                                error!(error = %e, "Failed to inflate the zlib-stream");
                                Some(GatewayLoopOutcome::Reconnect {
                                    cause: ReconnectCause::Failure,
                                    kind: DisconnectKind::StreamError,
                                    reason: format!("zlib-stream: {e}"),
                                })
                            }
                        },
                        None => match Gateway::decompress_zlib(&bytes) {
                            Ok(text) => {
                                let actions = self.core.frame(&text, Instant::now(), rand::random());
                                self.run_actions(actions, Some(&text)).await
                            }
                            Err(e) => {
                                warn!("Failed to decompress binary gateway frame ({} bytes): {}", bytes.len(), e);
                                None
                            }
                        },
                    },
                    Some(Ok(WsMessage::Close(frame))) => {
                        match &frame {
                            Some(f) => info!("Gateway connection closed: code={} reason={}", f.code, f.reason),
                            None => info!("Gateway connection closed"),
                        }
                        let code = frame.as_ref().map(|f| u16::from(f.code));
                        let reason = frame.map(|f| f.reason.to_string()).unwrap_or_default();
                        Some(GatewayLoopOutcome::Closed { code, reason })
                    }
                    Some(Err(e)) => {
                        error!(error = %e, "WebSocket error");
                        Some(GatewayLoopOutcome::Reconnect {
                            cause: ReconnectCause::Failure,
                            kind: DisconnectKind::StreamError,
                            reason: e.to_string(),
                        })
                    }
                    None => {
                        info!("WebSocket stream ended");
                        Some(GatewayLoopOutcome::Reconnect {
                            cause: ReconnectCause::Failure,
                            kind: DisconnectKind::StreamEnded,
                            reason: String::new(),
                        })
                    }
                    _ => None,
                },
                _ = wake => {
                    let actions = self.core.tick(Instant::now(), rand::random());
                    self.run_actions(actions, None).await
                }
            };

            if let Some(outcome) = ended {
                return outcome;
            }
        }
    }

    /// Carry out the core's actions. `raw` is the frame that produced them,
    /// if any. Returns an outcome when one of the actions ends the
    /// connection.
    async fn run_actions(
        &mut self,
        actions: Vec<Action>,
        raw: Option<&str>,
    ) -> Option<GatewayLoopOutcome> {
        for action in actions {
            match action {
                Action::Received { op, s, t } => {
                    if let Some(raw) = raw {
                        with_sink(&self.events, |sink| {
                            sink.emit(GatewayEvent::Frame {
                                op,
                                s,
                                t,
                                raw: raw.to_string(),
                            })
                        });
                    }
                }
                Action::Live => self.status(GatewayStatus::Live, None),
                Action::Send(text) => {
                    if let Err(e) = send_text(&self.writer, text).await {
                        error!(error = %e, "Failed to send gateway frame");
                    }
                }
                Action::Identify => {
                    let mut d = self.hooks.identify(self.core.token(), &self.identify).await;
                    self.carry_presence(&mut d);
                    self.core.identified(&d);
                    match send_text(&self.writer, json!({ "op": 2, "d": d }).to_string()).await {
                        Ok(()) => info!("Sent identify payload"),
                        Err(e) => error!(error = %e, "Failed to send identify payload"),
                    }
                }
                Action::Dispatch { event_type, data } => {
                    if event_type == "READY" {
                        subscriptions::lock(&self.subscriptions).session_started();
                    }
                    // A frames()-only caller drops the receiver: skip the
                    // event, and say so once rather than per dispatch.
                    if self.event_sender.receiver_count() == 0 {
                        if !self.warned_no_receivers {
                            self.warned_no_receivers = true;
                            warn!("The DispatchEvent receiver was dropped; dispatches are not broadcast while none is subscribed");
                        }
                        continue;
                    }
                    // A receiver dropped since the count was read just misses this one.
                    let _ = self.event_sender.send(DispatchEvent::new(event_type, data));
                }
                Action::Reconnect { cause, kind } => {
                    warn!(?cause, ?kind, "Ending gateway connection");
                    self.publish();
                    return Some(GatewayLoopOutcome::Reconnect {
                        cause,
                        kind,
                        reason: String::new(),
                    });
                }
            }
        }
        self.publish();
        self.flush_presence().await;
        self.flush_subscriptions().await;
        None
    }

    /// Put the caller's presence, if any, into the IDENTIFY payload `d`.
    fn carry_presence(&self, d: &mut Value) {
        let mut slot = lock_presence(&self.presence);
        if let (Some(presence), Some(fields)) = (slot.presence.clone(), d.as_object_mut()) {
            fields.insert("presence".to_string(), presence);
            slot.unsent = false;
        }
    }

    /// Send the caller's presence once the connection is live, if it has not
    /// reached Discord on this session (set while the socket was down, or
    /// after IDENTIFY went out).
    async fn flush_presence(&self) {
        if self.core.stage() != ConnectionStage::Connected || !lock_presence(&self.presence).unsent
        {
            return;
        }
        // Writer first, then the slot: see `Gateway::update_presence`.
        let mut writer = self.writer.write().await;
        let Some(w) = writer.as_mut() else {
            return;
        };
        let unsent = {
            let mut slot = lock_presence(&self.presence);
            if slot.unsent {
                slot.unsent = false;
                slot.presence.clone()
            } else {
                None
            }
        };
        let Some(presence) = unsent else {
            return;
        };
        let frame = json!({ "op": 3, "d": presence }).to_string();
        match w.send(WsMessage::Text(frame.into())).await {
            Ok(()) => subscriptions::lock(&self.subscriptions).other_frame_written(Instant::now()),
            Err(e) => {
                error!(error = %e, "Failed to send the presence update");
                lock_presence(&self.presence).unsent = true;
            }
        }
    }

    /// When the next subscription this session has not been sent may go
    /// out, once the connection is live.
    fn subscription_deadline(&self) -> Option<Instant> {
        if self.core.stage() != ConnectionStage::Connected {
            return None;
        }
        subscriptions::lock(&self.subscriptions).next_send_at(Instant::now())
    }

    /// Send the next subscription this session has not been sent, once the
    /// connection is live and the gap after the last one has passed: all of
    /// them after READY, one per gap, and the ones asked for while it was
    /// not live.
    async fn flush_subscriptions(&self) {
        if self
            .subscription_deadline()
            .is_none_or(|at| at > Instant::now())
        {
            return;
        }
        if let Err(e) = subscriptions::flush(&self.writer, &self.subscriptions).await {
            error!(error = %e, "Failed to send a guild subscription");
        }
    }

    /// After a close with 4002, drop the subscription it is blamed on, if
    /// any, and report it.
    fn drop_rejected_subscription(&self) {
        let Some(key) = subscriptions::lock(&self.subscriptions).drop_rejected(Instant::now())
        else {
            return;
        };
        warn!(
            guild_id = key.guild_id,
            op = key.op,
            "Close 4002 after a guild subscription; dropped it so it is not sent again"
        );
        self.emit(GatewayEvent::SubscriptionDropped {
            guild_id: key.guild_id,
            op: key.op,
        });
    }

    /// The wait before the next connect, from the caller's pacing hook.
    fn reconnect_delay(&mut self, cause: ReconnectCause) -> Duration {
        let hooks = &self.hooks;
        self.core
            .reconnect_delay(cause, rand::random(), |cause, backoff, held, rand| {
                hooks.delay(cause, backoff, held, rand)
            })
    }

    fn status(&self, status: GatewayStatus, detail: Option<String>) {
        with_sink(&self.events, |sink| sink.status(status, detail));
    }

    fn emit(&self, event: GatewayEvent) {
        with_sink(&self.events, |sink| sink.emit(event));
    }

    /// Copy the core's state into the snapshot the public getters read.
    fn publish(&self) {
        let mut shared = self.shared.lock().unwrap_or_else(|e| e.into_inner());
        shared.stage = self.core.stage();
        shared.latency = self.core.latency();
        shared.last_ack = self.core.last_ack();
        shared.heartbeat_requests = self.core.heartbeat_requests();
        shared.session = self.core.session();
    }
}

/// Whether `url` asks for `zlib-stream` transport compression.
fn negotiates_zlib_stream(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|url| {
        url.query_pairs()
            .any(|(key, value)| key == "compress" && value == "zlib-stream")
    })
}

/// The inflater of one `zlib-stream` connection.
///
/// Discord compresses the whole connection as one zlib stream, so a message
/// refers back to the ones before it, and it may span several binary frames.
/// Frames are buffered until one ends at a sync flush, and the message is then
/// inflated with the context the earlier messages left.
// shortcut: no cap on a message's compressed or inflated size, so the gateway
// is trusted; add one if a gateway URL may point at an untrusted server.
struct ZlibStream {
    inflater: Decompress,
    /// Compressed bytes of the message still being received.
    pending: Vec<u8>,
    /// The last message inflated, reused so it allocates only when a message
    /// is larger than every one before it.
    text: Vec<u8>,
}

impl ZlibStream {
    fn new() -> Self {
        Self {
            inflater: Decompress::new(true),
            pending: Vec::new(),
            text: Vec::new(),
        }
    }

    /// Add one binary frame. Returns the message it completes, or `None`
    /// while the message continues in a later frame.
    ///
    /// After an error the stream cannot be read any further.
    fn push(&mut self, frame: &[u8]) -> std::result::Result<Option<&str>, String> {
        self.pending.extend_from_slice(frame);
        if !self.pending.ends_with(&ZLIB_SYNC_FLUSH_SUFFIX) {
            return Ok(None);
        }
        self.text.clear();
        let mut input = self.pending.as_slice();
        loop {
            // `decompress_vec` writes only into spare capacity.
            self.text.reserve(4 * input.len() + 1024);
            let (read, written) = (self.inflater.total_in(), self.inflater.total_out());
            self.inflater
                .decompress_vec(input, &mut self.text, FlushDecompress::Sync)
                .map_err(|e| e.to_string())?;
            let consumed = (self.inflater.total_in() - read) as usize;
            input = &input[consumed..];
            // Room left over means the flush wrote out everything. A message
            // that filled the room exactly comes back here once more: the
            // reserve adds room and the call, with no input, writes nothing.
            if input.is_empty() && self.text.len() < self.text.capacity() {
                break;
            }
            if consumed == 0 && self.inflater.total_out() == written {
                return Err("the stream ended or stalled inside a message".to_string());
            }
        }
        self.pending.clear();
        std::str::from_utf8(&self.text)
            .map(Some)
            .map_err(|e| e.to_string())
    }
}

impl Gateway {
    /// Inflate a binary frame on a connection without transport compression:
    /// a payload Discord compressed on its own (IDENTIFY `"compress": true`),
    /// with a zlib header or as raw deflate.
    fn decompress_zlib(bytes: &[u8]) -> std::result::Result<String, String> {
        use std::io::Read;

        // Try zlib (deflate with zlib header — the most common Discord format)
        let mut decoder = flate2::read::ZlibDecoder::new(bytes);
        let mut out = String::new();
        if decoder.read_to_string(&mut out).is_ok() {
            return Ok(out);
        }

        // Fall back to raw deflate (no zlib header)
        let mut decoder = flate2::read::DeflateDecoder::new(bytes);
        let mut out = String::new();
        decoder
            .read_to_string(&mut out)
            .map_err(|e| e.to_string())?;
        Ok(out)
    }
}

impl Drop for Gateway {
    fn drop(&mut self) {
        if let Some(tx) = self.shutdown_tx.take() {
            let _ = tx.try_send(());
        }
    }
}

#[cfg(test)]
mod tests {
    use std::io::Write;

    use flate2::write::ZlibEncoder;
    use flate2::Compression;

    use super::*;

    /// Messages compressed the way `zlib-stream` does it: one stream for the
    /// connection, sync-flushed after each message.
    fn zlib_stream_frames(messages: &[&str]) -> Vec<Vec<u8>> {
        let mut encoder = ZlibEncoder::new(Vec::new(), Compression::default());
        let mut frames = Vec::new();
        let mut seen = 0;
        for message in messages {
            encoder.write_all(message.as_bytes()).unwrap();
            encoder.flush().unwrap();
            frames.push(encoder.get_ref()[seen..].to_vec());
            seen = encoder.get_ref().len();
        }
        frames
    }

    #[test]
    fn retry_delay_stops_doubling_at_a_minute() {
        let secs: Vec<u64> = [0, 1, 5, 6, 63, 64, u32::MAX]
            .into_iter()
            .map(|attempt| retry_delay(attempt).as_secs())
            .collect();
        assert_eq!(
            secs,
            [1, 2, 32, 60, 60, 60, 60],
            "2^64 used to overflow: a panic in debug, no backoff in release"
        );
    }

    #[tokio::test]
    async fn a_zero_event_buffer_is_raised_to_one() {
        let (gateway, mut events) = Gateway::new("tok".to_string(), None, 0);
        gateway
            .event_sender()
            .send(DispatchEvent::new("READY".to_string(), Value::Null))
            .expect("a receiver is held");
        assert_eq!(events.recv().await.unwrap().event_type, "READY");
    }

    #[test]
    fn a_connect_timeout_of_duration_max_does_not_overflow_the_deadline() {
        let (gateway, _) = Gateway::new("tok".to_string(), None, 1);
        let gateway = gateway.with_connect_timeout(Duration::MAX);
        assert!(
            tokio::time::Instant::now()
                .checked_add(gateway.connect_timeout)
                .is_some(),
            "connect() adds the timeout to now, which panicked on overflow"
        );
    }

    #[test]
    fn zlib_negotiates_zlib_stream_and_none_negotiates_nothing() {
        let (gateway, _) = Gateway::new("tok".to_string(), None, 1);
        assert!(!negotiates_zlib_stream(gateway.gateway_url()));
        let gateway = gateway.with_compression(CompressionKind::Zlib);
        assert!(negotiates_zlib_stream(gateway.gateway_url()));
    }

    /// The third message repeats text from the ones before it, so it is
    /// encoded as references into them, and only the context they left can
    /// inflate it: a frame inflated on its own did not decode. The last one
    /// inflates to far more than the room reserved for its input.
    #[test]
    fn zlib_stream_inflates_each_message_once_its_last_frame_arrives() {
        let large = format!(r#"{{"op":0,"t":"X","s":3,"d":"{}"}}"#, "a".repeat(100_000));
        let messages = [
            r#"{"op":10,"d":{"heartbeat_interval":41250}}"#,
            r#"{"op":0,"t":"READY","s":1,"d":{"session_id":"abc"}}"#,
            r#"{"op":0,"t":"MESSAGE_CREATE","s":2,"d":{"session_id":"abc"}}"#,
            large.as_str(),
        ];
        let frames = zlib_stream_frames(&messages);
        assert_ne!(
            Gateway::decompress_zlib(&frames[2]).ok().as_deref(),
            Some(messages[2]),
            "the third message must depend on the earlier ones"
        );

        let mut stream = ZlibStream::new();
        assert_eq!(stream.push(&frames[0]), Ok(Some(messages[0])));
        let (head, tail) = frames[1].split_at(frames[1].len() / 2);
        assert_eq!(stream.push(head), Ok(None), "half a message waits");
        assert_eq!(stream.push(tail), Ok(Some(messages[1])));
        assert_eq!(stream.push(&frames[2]), Ok(Some(messages[2])));
        assert_eq!(stream.push(&frames[3]), Ok(Some(messages[3])));
    }

    /// A message that fills the room left for it exactly is complete, not a
    /// stream stalled inside a message.
    #[test]
    fn zlib_stream_inflates_a_message_that_exactly_fills_its_room() {
        let messages: Vec<String> = [2_000, 40_000, 100_000]
            .into_iter()
            .map(|len| format!(r#"{{"op":0,"d":"{}"}}"#, "b".repeat(len)))
            .collect();
        let frames = zlib_stream_frames(&messages.iter().map(String::as_str).collect::<Vec<_>>());

        let mut stream = ZlibStream::new();
        for (message, frame) in messages.iter().zip(&frames) {
            stream.text = Vec::with_capacity(message.len());
            assert_eq!(
                stream.text.capacity(),
                message.len(),
                "the room must be exactly the message for this test to mean anything"
            );
            assert_eq!(stream.push(frame), Ok(Some(message.as_str())));
        }
    }
}
