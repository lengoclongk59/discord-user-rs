//! Per-connection gateway state machine, free of I/O.
//!
//! [`GatewayCore`] turns inbound frames and clock ticks into [`Action`]s for the
//! supervisor in `gateway.rs` to carry out. It never touches the socket, never
//! reads a clock and never draws a random number: the supervisor passes `now`
//! and `rand` in with every input. That is what lets the unit tests at the
//! bottom of this file drive every transition with exact timings and no socket.

use std::collections::HashSet;
use std::fmt;
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tracing::{debug, info, warn};

use super::{DisconnectKind, GatewayPayload, Opcode};
use crate::types::{ConnectionStage, GatewayIntents};

/// Heartbeat interval assumed before HELLO arrives (Discord's usual value).
pub(crate) const DEFAULT_HEARTBEAT_INTERVAL: Duration = Duration::from_millis(41_250);

/// Cap on a HELLO-supplied interval, so a malformed HELLO cannot stretch the
/// read timeout without bound.
const MAX_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(300);

/// Floor of the reconnect backoff ladder.
pub const BACKOFF_MIN: Duration = Duration::from_secs(1);
/// Ceiling of the reconnect backoff ladder.
pub const BACKOFF_MAX: Duration = Duration::from_secs(60);
/// Wait before a RESUME that Discord itself asked for, when the ladder is at
/// its floor. Not zero: a connection that is closed straight after opening
/// must not spin.
pub const FAST_RECONNECT: Duration = Duration::from_millis(250);
/// Window Discord specifies before re-IDENTIFYing after a session is lost.
/// IDENTIFY is budgeted per day, so this wait is kept and jittered.
pub const INVALID_SESSION_MIN: Duration = Duration::from_secs(1);
/// Upper end of the IDENTIFY window; see [`INVALID_SESSION_MIN`].
pub const INVALID_SESSION_MAX: Duration = Duration::from_secs(5);

/// Why a connection is being replaced. Drives how long the supervisor waits
/// before the next connect.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ReconnectCause {
    /// Discord asked this connection to move (op 7, a resumable op 9), or
    /// closed it with a code after which a RESUME may work. The next connect
    /// RESUMEs if a session is held.
    Resume,
    /// The session is gone; the next connect must IDENTIFY.
    Identify,
    /// An ordinary failure: a dropped socket, an unacknowledged heartbeat, a
    /// read timeout, a refused connect.
    Failure,
}

/// One reconnect's wait, and the backoff to carry into the next one.
///
/// The ladder advances on every cause, so a burst of reconnects slows down
/// whatever caused them. Only the caller resets it, once a connection has
/// proven stable.
///
/// - [`ReconnectCause::Resume`] with a session held, while the ladder is at
///   its floor: [`FAST_RECONNECT`]. A RESUME costs no IDENTIFY.
/// - [`ReconnectCause::Identify`]: a jittered wait in
///   [`INVALID_SESSION_MIN`]..[`INVALID_SESSION_MAX`], or the current backoff
///   if that is longer.
/// - Anything else: the current backoff.
///
/// `rand` is a draw in `0.0..=1.0`, passed in so the result is deterministic.
pub fn plan_reconnect(
    cause: ReconnectCause,
    backoff: Duration,
    session_held: bool,
    rand: f64,
) -> (Duration, Duration) {
    let next = (backoff * 2).min(BACKOFF_MAX);
    let wait = match cause {
        ReconnectCause::Identify => {
            let span = INVALID_SESSION_MAX - INVALID_SESSION_MIN;
            (INVALID_SESSION_MIN + span.mul_f64(rand.clamp(0.0, 1.0))).max(backoff)
        }
        ReconnectCause::Resume if session_held && backoff <= BACKOFF_MIN => FAST_RECONNECT,
        ReconnectCause::Resume | ReconnectCause::Failure => backoff,
    };
    (wait, next)
}

/// One thing the supervisor must do on the core's behalf.
#[derive(Debug, Clone, PartialEq)]
pub(crate) enum Action {
    /// A frame was decoded. Always the first action of [`GatewayCore::frame`],
    /// so the raw frame reaches the event stream before anything it causes.
    Received {
        op: u8,
        s: Option<u64>,
        t: Option<String>,
    },
    /// The connection reached READY or RESUMED.
    Live,
    /// Write this text frame to the socket.
    Send(String),
    /// Build an IDENTIFY payload and send it. The payload needs the client
    /// build number, which may require a fetch, so the supervisor builds it.
    Identify,
    /// Broadcast a dispatch to [`DispatchEvent`](crate::events::DispatchEvent)
    /// subscribers.
    Dispatch { event_type: String, data: Value },
    /// End this connection and open a new one.
    Reconnect {
        cause: ReconnectCause,
        kind: DisconnectKind,
    },
}

/// What a RESUME needs to take a gateway session over: read it with
/// [`Gateway::session_snapshot`](super::Gateway::session_snapshot) and hand
/// it to [`Gateway::with_session`](super::Gateway::with_session), for
/// instance in the next process.
///
/// With the token, `session_id` lets its holder resume the session and read
/// what it replays, so `Debug` prints it as `<redacted>`. Store a snapshot
/// as carefully as the token.
#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SessionSnapshot {
    /// READY's `session_id`.
    pub session_id: String,
    /// The last sequence number received; Discord replays what came after it.
    pub seq: u64,
    /// Where a RESUME connects: READY's `resume_gateway_url` with the gateway
    /// URL's query. `None` RESUMEs through the gateway URL.
    pub resume_url: Option<String>,
}

impl fmt::Debug for SessionSnapshot {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("SessionSnapshot")
            .field("session_id", &"<redacted>")
            .field("seq", &self.seq)
            .field("resume_url", &self.resume_url)
            .finish()
    }
}

/// The state of one gateway session across its connections.
///
/// The sequence number is taken from every frame that carries `s`, whatever
/// its type: presence and member-list dispatches count like messages.
/// Heartbeats and RESUME send the latest one, so a RESUME replays only what
/// this client has not received. A client that noted `s` for some types only
/// was replayed the frames it had already handled.
#[derive(Debug)]
pub(crate) struct GatewayCore {
    base_url: String,
    token: String,
    session_id: Option<String>,
    seq: Option<u64>,
    /// READY's `resume_gateway_url`, with the base URL's query appended.
    resume_url: Option<String>,
    stage: ConnectionStage,
    heartbeat_interval: Duration,
    next_heartbeat: Option<Instant>,
    awaiting_ack: bool,
    last_heartbeat_sent: Option<Instant>,
    latency: Option<Duration>,
    /// When the last heartbeat ACK arrived, on any connection.
    last_ack: Option<Instant>,
    /// Heartbeat requests (op 1) answered, on every connection.
    heartbeat_requests: u64,
    /// When the current connection last showed a sign of life (opened, or a
    /// frame arrived). The read timeout counts from here.
    last_frame_at: Option<Instant>,
    /// Ids of the guilds a bot's READY sent as unavailable, still awaiting their
    /// GUILD_CREATE or GUILD_DELETE.
    pending_guilds: HashSet<String>,
    /// The last IDENTIFY asked for the GUILDS intent, or sent no intents.
    /// Without it a bot gets no GUILD_CREATE for the guilds READY lists.
    guilds_intent: bool,
    /// The current connection reached READY or RESUMED.
    live: bool,
    /// The current connection has had a heartbeat acknowledged since going
    /// live. Only this resets the backoff ladder.
    stable: bool,
    backoff: Duration,
}

impl GatewayCore {
    pub(crate) fn new(base_url: String, token: String) -> Self {
        Self {
            base_url,
            token,
            session_id: None,
            seq: None,
            resume_url: None,
            stage: ConnectionStage::Disconnected,
            heartbeat_interval: DEFAULT_HEARTBEAT_INTERVAL,
            next_heartbeat: None,
            awaiting_ack: false,
            last_heartbeat_sent: None,
            latency: None,
            last_ack: None,
            heartbeat_requests: 0,
            last_frame_at: None,
            pending_guilds: HashSet::new(),
            guilds_intent: true,
            live: false,
            stable: false,
            backoff: BACKOFF_MIN,
        }
    }

    pub(crate) fn stage(&self) -> ConnectionStage {
        self.stage
    }

    pub(crate) fn latency(&self) -> Option<Duration> {
        self.latency
    }

    pub(crate) fn last_ack(&self) -> Option<Instant> {
        self.last_ack
    }

    pub(crate) fn heartbeat_requests(&self) -> u64 {
        self.heartbeat_requests
    }

    pub(crate) fn token(&self) -> &str {
        &self.token
    }

    /// Whether a RESUME is possible: both a session id and a sequence are held.
    pub(crate) fn has_session(&self) -> bool {
        self.session_id.is_some() && self.seq.is_some()
    }

    /// The held session, when a RESUME is possible.
    pub(crate) fn session(&self) -> Option<SessionSnapshot> {
        let seq = self.seq?;
        Some(SessionSnapshot {
            session_id: self.session_id.clone()?,
            seq,
            resume_url: self.resume_url.clone(),
        })
    }

    /// Hold `session`, so the next connect opens its resume URL and RESUMEs
    /// it after HELLO.
    pub(crate) fn seed(&mut self, session: SessionSnapshot) {
        self.session_id = Some(session.session_id);
        self.seq = Some(session.seq);
        self.resume_url = session.resume_url;
    }

    /// The URL the next connection should open: READY's resume URL while a
    /// session is held and no connect to it has failed, the base URL
    /// otherwise.
    pub(crate) fn connect_url(&self) -> &str {
        match &self.resume_url {
            Some(url) if self.has_session() => url,
            _ => &self.base_url,
        }
    }

    /// Opening a socket at [`Self::connect_url`] failed. A held session
    /// RESUMEs through the base URL from now on: the resume host may be what
    /// is unreachable, and the base URL may be a proxy that the resume host
    /// bypasses. Discord accepts a RESUME there, with more disconnects.
    pub(crate) fn connect_failed(&mut self) {
        self.resume_url = None;
    }

    /// Use `token` for the next connection. A held session belongs to the
    /// token it was opened with, so a different token drops it.
    pub(crate) fn set_token(&mut self, token: String) {
        if token != self.token {
            if self.has_session() {
                warn!("Gateway credential changed; dropping the session and identifying");
            }
            self.clear_session();
            self.token = token;
        }
    }

    /// The supervisor sent IDENTIFY with the payload `d`.
    pub(crate) fn identified(&mut self, d: &Value) {
        let guilds = u64::from(GatewayIntents::GUILDS.bits());
        self.guilds_intent = d["intents"].as_u64().is_none_or(|bits| bits & guilds != 0);
    }

    /// The supervisor is about to open a new socket.
    pub(crate) fn connecting(&mut self) {
        self.stage = ConnectionStage::Connecting;
    }

    /// A socket is open. Resets the per-connection state and starts the read
    /// timeout.
    pub(crate) fn opened(&mut self, now: Instant) {
        self.reset_connection();
        self.stage = ConnectionStage::Connecting;
        self.last_frame_at = Some(now);
    }

    /// The current connection is over. `clear_session` drops the session, so
    /// the next connection IDENTIFYs instead of RESUMEing.
    pub(crate) fn connection_lost(&mut self, clear_session: bool) {
        self.reset_connection();
        self.stage = ConnectionStage::Disconnected;
        if clear_session {
            self.clear_session();
        }
    }

    /// How long to wait before the next connect, advancing the ladder.
    /// `planner` has the shape of [`plan_reconnect`].
    pub(crate) fn reconnect_delay(
        &mut self,
        cause: ReconnectCause,
        rand: f64,
        planner: impl FnOnce(ReconnectCause, Duration, bool, f64) -> (Duration, Duration),
    ) -> Duration {
        let (wait, next) = planner(cause, self.backoff, self.has_session(), rand);
        self.backoff = next;
        wait
    }

    fn reset_connection(&mut self) {
        self.next_heartbeat = None;
        self.awaiting_ack = false;
        self.last_heartbeat_sent = None;
        self.last_frame_at = None;
        self.live = false;
        self.stable = false;
    }

    fn clear_session(&mut self) {
        self.session_id = None;
        self.seq = None;
        self.resume_url = None;
    }

    /// The earliest instant at which [`Self::tick`] has work to do.
    pub(crate) fn next_deadline(&self) -> Option<Instant> {
        [self.read_deadline(), self.next_heartbeat]
            .into_iter()
            .flatten()
            .min()
    }

    fn read_deadline(&self) -> Option<Instant> {
        self.last_frame_at
            .map(|at| at + self.heartbeat_interval * 2)
    }

    /// Handle one inbound text frame.
    pub(crate) fn frame(&mut self, text: &str, now: Instant, rand: f64) -> Vec<Action> {
        self.last_frame_at = Some(now);
        let payload: GatewayPayload = match crate::json::from_str(text) {
            Ok(p) => p,
            Err(e) => {
                warn!(error = %e, "Undecodable gateway frame ignored");
                return Vec::new();
            }
        };
        if let Some(s) = payload.s {
            self.seq = Some(s);
        }

        let mut actions = vec![Action::Received {
            op: payload.op,
            s: payload.s,
            t: payload.t.clone(),
        }];
        match Opcode::from(payload.op) {
            Opcode::Hello => {
                self.on_hello(payload.d.as_ref(), now, rand);
                actions.push(self.handshake());
            }
            Opcode::HeartbeatAck => {
                if let Some(sent) = self.last_heartbeat_sent {
                    self.latency = Some(now.saturating_duration_since(sent));
                }
                self.last_ack = Some(now);
                self.awaiting_ack = false;
                if self.live && !self.stable {
                    self.stable = true;
                    self.backoff = BACKOFF_MIN;
                }
                debug!("Received heartbeat ACK");
            }
            Opcode::Dispatch => {
                if let Some(event_type) = payload.t {
                    self.on_dispatch(event_type, payload.d, &mut actions);
                }
            }
            Opcode::Heartbeat => {
                // Discord may ask for a heartbeat ahead of schedule and
                // expects it at once.
                debug!("Gateway requested a heartbeat (op 1)");
                self.heartbeat_requests += 1;
                actions.push(self.beat(now));
                // That beat stands in for the next scheduled one. Restarting
                // the schedule also gives its ACK a full interval to arrive
                // before the zombie check looks for it.
                if self.next_heartbeat.is_some() {
                    self.next_heartbeat = Some(now + self.heartbeat_interval);
                }
            }
            Opcode::Reconnect => {
                warn!("Received reconnect request (op 7)");
                actions.push(Action::Reconnect {
                    cause: ReconnectCause::Resume,
                    kind: DisconnectKind::ReconnectRequest,
                });
            }
            Opcode::InvalidSession => {
                let resumable = payload.d.as_ref().and_then(Value::as_bool).unwrap_or(false);
                warn!(resumable, "Received Invalid Session (op 9)");
                let kind = DisconnectKind::InvalidSession { resumable };
                if resumable && self.has_session() {
                    actions.push(Action::Reconnect {
                        cause: ReconnectCause::Resume,
                        kind,
                    });
                } else {
                    if resumable {
                        warn!("Op 9 said resumable but no session is held; identifying instead");
                    }
                    self.clear_session();
                    actions.push(Action::Reconnect {
                        cause: ReconnectCause::Identify,
                        kind,
                    });
                }
            }
            opcode => debug!("Received opcode: {:?}", opcode),
        }
        actions
    }

    fn on_hello(&mut self, d: Option<&Value>, now: Instant, rand: f64) {
        debug!("Received Hello");
        self.stage = ConnectionStage::Handshake;
        let Some(interval_ms) = d.and_then(|d| d["heartbeat_interval"].as_u64()) else {
            return;
        };
        self.heartbeat_interval = Duration::from_millis(interval_ms).min(MAX_HEARTBEAT_INTERVAL);
        self.awaiting_ack = false;
        self.last_heartbeat_sent = None;
        // Jittered first heartbeat, per the gateway spec.
        self.next_heartbeat = Some(now + self.heartbeat_interval.mul_f64(rand.clamp(0.0, 1.0)));
    }

    fn on_dispatch(&mut self, event_type: String, d: Option<Value>, actions: &mut Vec<Action>) {
        debug!("Dispatch event: {}", event_type);
        // CACHE_READY follows the dispatch that completes the cache, so a
        // subscriber never hears "ready" before the last guild it covers.
        let mut cache_is_ready = false;
        match event_type.as_str() {
            "READY" => {
                self.stage = ConnectionStage::Connected;
                self.live = true;
                actions.push(Action::Live);
                if let Some(d) = &d {
                    if let Some(sid) = d["session_id"].as_str() {
                        // A session id lets its holder resume this gateway, so
                        // it stays out of info-level logs.
                        debug!("Captured session_id: {}", sid);
                        self.session_id = Some(sid.to_string());
                    }
                    self.resume_url = d["resume_gateway_url"]
                        .as_str()
                        .map(|url| with_query_of(url, &self.base_url));
                    // Only a bot with the GUILDS intent gets a GUILD_CREATE
                    // per guild READY lists as unavailable. A user's READY
                    // already carries every available guild in full, and
                    // nothing documents when its outage guilds return.
                    self.pending_guilds = if d["user"]["bot"] == true && self.guilds_intent {
                        unavailable_guild_ids(d)
                    } else {
                        HashSet::new()
                    };
                    debug!(
                        "READY: waiting for {} unavailable guild(s) before CACHE_READY",
                        self.pending_guilds.len()
                    );
                    cache_is_ready = self.pending_guilds.is_empty();
                }
            }
            // A pending guild resolves with its GUILD_CREATE, or with a
            // GUILD_DELETE when it is in an outage or the user left it. Other
            // guild ids (a guild joined after READY) do not count.
            "GUILD_CREATE" | "GUILD_DELETE" => {
                let id = d.as_ref().and_then(|d| d["id"].as_str());
                if id.is_some_and(|id| self.pending_guilds.remove(id))
                    && self.pending_guilds.is_empty()
                {
                    info!("All guilds received — firing CACHE_READY");
                    cache_is_ready = true;
                }
            }
            "RESUMED" => {
                self.stage = ConnectionStage::Connected;
                self.live = true;
                actions.push(Action::Live);
                info!("Session successfully resumed");
            }
            _ => {}
        }
        actions.push(Action::Dispatch {
            event_type,
            data: d.unwrap_or(Value::Null),
        });
        if cache_is_ready {
            actions.push(cache_ready());
        }
    }

    /// Advance the clock. Fires whatever is due at `now`.
    pub(crate) fn tick(&mut self, now: Instant, _rand: f64) -> Vec<Action> {
        if self.read_deadline().is_some_and(|at| now >= at) {
            warn!(read_timeout = ?self.heartbeat_interval * 2, "No gateway frame within the read timeout; the connection may be dead");
            return vec![Action::Reconnect {
                cause: ReconnectCause::Failure,
                kind: DisconnectKind::ReadTimeout,
            }];
        }

        let mut actions = Vec::new();
        if let Some(due) = self.next_heartbeat {
            if now >= due {
                // Discord's zombie rule: no ACK since the last heartbeat means
                // the connection is dead, whatever the socket says. Not before
                // READY or RESUMED: an ACK may wait behind a READY still in
                // transit (one took 53 s), and the read timeout covers that.
                if self.awaiting_ack && self.live {
                    warn!("Previous heartbeat was never acknowledged; treating the connection as a zombie");
                    return vec![Action::Reconnect {
                        cause: ReconnectCause::Failure,
                        kind: DisconnectKind::Zombie,
                    }];
                }
                actions.push(self.beat(now));
                let next = due + self.heartbeat_interval;
                self.next_heartbeat = Some(if next > now {
                    next
                } else {
                    now + self.heartbeat_interval
                });
            }
        }
        actions
    }

    /// A heartbeat carrying the latest sequence, recorded as awaiting its ACK.
    fn beat(&mut self, now: Instant) -> Action {
        self.last_heartbeat_sent = Some(now);
        self.awaiting_ack = true;
        Action::Send(json!({ "op": 1, "d": self.seq }).to_string())
    }

    /// RESUME when a session is held, IDENTIFY otherwise.
    fn handshake(&mut self) -> Action {
        match self.resume_payload() {
            Some(resume) => {
                self.stage = ConnectionStage::Resuming;
                Action::Send(resume)
            }
            None => {
                self.stage = ConnectionStage::Identifying;
                Action::Identify
            }
        }
    }

    fn resume_payload(&self) -> Option<String> {
        let (sid, seq) = (self.session_id.as_ref()?, self.seq?);
        Some(json!({ "op": 6, "d": { "token": gateway_token(&self.token), "session_id": sid, "seq": seq } }).to_string())
    }
}

/// The token as the gateway expects it.
///
/// Discord's gateway expects the raw token — no `Bot ` / `Bearer ` prefix. The
/// same token in `DiscordHttpClient` carries the prefix verbatim for the HTTP
/// `Authorization` header (see `client::DiscordHttpClient::auth_header_value`),
/// so it is stripped here for gateway payloads only.
pub(crate) fn gateway_token(token: &str) -> &str {
    let token = token.trim_start();
    token
        .strip_prefix("Bot ")
        .or_else(|| token.strip_prefix("Bearer "))
        .unwrap_or(token)
}

/// Whether `token` is a bot token, which IDENTIFYs as a bot rather than as a
/// user client. Leading whitespace is ignored, as the HTTP client does.
pub(crate) fn is_bot_token(token: &str) -> bool {
    token.trim_start().starts_with("Bot ")
}

/// Ids of the guilds a bot's READY sent as unavailable, which arrive later
/// through GUILD_CREATE. Geo-restricted guilds never become available, so
/// they are not awaited.
fn unavailable_guild_ids(ready: &Value) -> HashSet<String> {
    let Some(guilds) = ready["guilds"].as_array() else {
        return HashSet::new();
    };
    guilds
        .iter()
        .filter(|g| g["unavailable"] == true && g["geo_restricted"] != true)
        .filter_map(|g| g["id"].as_str().map(str::to_owned))
        .collect()
}

/// `url` with `base`'s query string, unless `url` already has one.
///
/// READY's `resume_gateway_url` is a bare host, and a connection to it must
/// carry the same `encoding` / `v` / `compress` parameters as the first one.
fn with_query_of(url: &str, base: &str) -> String {
    let query = url::Url::parse(base)
        .ok()
        .and_then(|b| b.query().map(str::to_owned));
    match (url::Url::parse(url), query) {
        (Ok(mut parsed), Some(query)) if parsed.query().is_none() => {
            parsed.set_query(Some(&query));
            parsed.to_string()
        }
        _ => url.to_string(),
    }
}

fn cache_ready() -> Action {
    Action::Dispatch {
        event_type: "CACHE_READY".to_string(),
        data: Value::Null,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const URL: &str = "wss://gateway.example/?encoding=json&v=9";

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn hello(interval_ms: u64) -> String {
        json!({ "op": 10, "d": { "heartbeat_interval": interval_ms } }).to_string()
    }

    fn ack() -> String {
        json!({ "op": 11 }).to_string()
    }

    fn dispatch(t: &str, s: u64, d: Value) -> String {
        json!({ "op": 0, "t": t, "s": s, "d": d }).to_string()
    }

    fn ready(session: &str) -> String {
        dispatch(
            "READY",
            1,
            json!({ "session_id": session, "resume_gateway_url": "wss://resume.example", "guilds": [] }),
        )
    }

    /// A core that has opened a socket at `t0` and received HELLO, with the
    /// first heartbeat jittered to land a full interval later.
    fn after_hello(interval_ms: u64) -> (GatewayCore, Instant) {
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        core.connecting();
        core.opened(t0);
        assert_eq!(
            frame(&mut core, &hello(interval_ms), t0, 1.0),
            vec![Action::Identify]
        );
        (core, t0)
    }

    /// The core's actions for one frame, minus the bookkeeping ones
    /// (`Received`, `Live`) that only feed the event stream.
    fn frame(core: &mut GatewayCore, text: &str, now: Instant, rand: f64) -> Vec<Action> {
        core.frame(text, now, rand)
            .into_iter()
            .filter(|a| !matches!(a, Action::Received { .. } | Action::Live))
            .collect()
    }

    fn sends_op(action: &Action, op: u64) -> bool {
        matches!(action, Action::Send(text) if serde_json::from_str::<Value>(text).unwrap()["op"] == op)
    }

    #[test]
    fn every_frame_is_reported_first_and_live_follows_ready() {
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        core.opened(t0);
        let actions = core.frame(&hello(45_000), t0, 1.0);
        assert_eq!(
            actions,
            vec![
                Action::Received {
                    op: 10,
                    s: None,
                    t: None
                },
                Action::Identify
            ]
        );
        let actions = core.frame(&ready("sess"), t0, 0.5);
        assert_eq!(
            actions[0],
            Action::Received {
                op: 0,
                s: Some(1),
                t: Some("READY".to_string())
            }
        );
        assert_eq!(actions[1], Action::Live);
        let actions = core.frame(&dispatch("RESUMED", 2, json!({})), t0, 0.5);
        assert_eq!(actions[1], Action::Live);
    }

    #[test]
    fn a_new_token_drops_the_session() {
        let (mut core, t0) = after_hello(45_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        core.connection_lost(false);
        core.set_token("tok".to_string());
        assert!(core.has_session(), "the same token keeps the session");
        core.set_token("other".to_string());
        assert!(!core.has_session());
        assert_eq!(core.connect_url(), URL);
        assert_eq!(core.token(), "other");
    }

    #[test]
    fn hello_is_answered_at_once() {
        let (core, _) = after_hello(45_000);
        assert_eq!(core.stage(), ConnectionStage::Identifying);
    }

    #[test]
    fn ready_records_session_and_fires_cache_ready_for_no_guilds() {
        let (mut core, t0) = after_hello(45_000);
        let actions = frame(&mut core, &ready("sess"), t0, 0.5);
        assert_eq!(actions.len(), 2);
        assert!(
            matches!(&actions[0], Action::Dispatch { event_type, .. } if event_type == "READY")
        );
        assert_eq!(actions[1], cache_ready(), "CACHE_READY follows READY");
        assert_eq!(core.stage(), ConnectionStage::Connected);
        assert_eq!(
            core.session().map(|s| s.session_id).as_deref(),
            Some("sess")
        );
        assert!(core.has_session());
    }

    fn bot_ready(guilds: Value) -> String {
        let user = json!({ "id": "1", "username": "bot", "bot": true });
        dispatch(
            "READY",
            1,
            json!({ "session_id": "s", "user": user, "guilds": guilds }),
        )
    }

    fn user_ready(guilds: Value) -> String {
        let user = json!({ "id": "1", "username": "me" });
        dispatch(
            "READY",
            1,
            json!({ "session_id": "s", "user": user, "guilds": guilds }),
        )
    }

    fn guild_event(t: &str, s: u64, id: &str) -> String {
        dispatch(t, s, json!({ "id": id }))
    }

    #[test]
    fn cache_ready_waits_for_every_unavailable_guild() {
        // Bot sessions: READY lists every guild as unavailable.
        let (mut core, t0) = after_hello(45_000);
        let ready = frame(
            &mut core,
            &bot_ready(json!([
                { "id": "1", "unavailable": true },
                { "id": "2", "unavailable": true }
            ])),
            t0,
            0.5,
        );
        assert!(!ready.contains(&cache_ready()), "two guilds are pending");
        let first = frame(&mut core, &guild_event("GUILD_CREATE", 2, "1"), t0, 0.5);
        assert_eq!(first.len(), 1);
        let second = frame(&mut core, &guild_event("GUILD_CREATE", 3, "2"), t0, 0.5);
        assert_eq!(second.len(), 2);
        assert!(
            matches!(&second[0], Action::Dispatch { event_type, .. } if event_type == "GUILD_CREATE")
        );
        assert_eq!(
            second[1],
            cache_ready(),
            "CACHE_READY follows the last GUILD_CREATE"
        );
    }

    #[test]
    fn cache_ready_follows_a_ready_with_full_guilds() {
        // User sessions: READY already carries the full guilds.
        let (mut core, t0) = after_hello(45_000);
        let ready = frame(
            &mut core,
            &user_ready(json!([
                { "id": "1", "properties": { "name": "one" }, "channels": [] },
                { "id": "2", "properties": { "name": "two" }, "channels": [] }
            ])),
            t0,
            0.5,
        );
        assert_eq!(ready.last(), Some(&cache_ready()), "nothing is pending");
        let later = frame(&mut core, &guild_event("GUILD_CREATE", 2, "1"), t0, 0.5);
        assert_eq!(later.len(), 1, "CACHE_READY fires once per READY");
    }

    #[test]
    fn a_guild_ready_did_not_list_does_not_count() {
        let (mut core, t0) = after_hello(45_000);
        frame(
            &mut core,
            &bot_ready(json!([{ "id": "1", "unavailable": true }])),
            t0,
            0.5,
        );
        let joined = frame(&mut core, &guild_event("GUILD_CREATE", 2, "9"), t0, 0.5);
        assert_eq!(joined.len(), 1, "a newly joined guild is not a pending one");
        let pending = frame(&mut core, &guild_event("GUILD_CREATE", 3, "1"), t0, 0.5);
        assert_eq!(pending.last(), Some(&cache_ready()));
    }

    #[test]
    fn guild_delete_resolves_a_pending_guild() {
        // An outage at connect, or a kick before the GUILD_CREATE, sends
        // GUILD_DELETE and no GUILD_CREATE.
        let (mut core, t0) = after_hello(45_000);
        frame(
            &mut core,
            &bot_ready(json!([
                { "id": "1", "unavailable": true },
                { "id": "2", "unavailable": true }
            ])),
            t0,
            0.5,
        );
        frame(&mut core, &guild_event("GUILD_CREATE", 2, "1"), t0, 0.5);
        let deleted = frame(
            &mut core,
            &dispatch("GUILD_DELETE", 3, json!({ "id": "2", "unavailable": true })),
            t0,
            0.5,
        );
        assert_eq!(deleted.last(), Some(&cache_ready()));
    }

    #[test]
    fn a_user_ready_does_not_wait_for_its_unavailable_guilds() {
        // A user's outage guild may stay away for hours with no GUILD_DELETE,
        // while every available guild is already in READY.
        let (mut core, t0) = after_hello(45_000);
        let ready = frame(
            &mut core,
            &user_ready(json!([
                { "id": "1", "properties": { "name": "one" } },
                { "id": "2", "unavailable": true }
            ])),
            t0,
            0.5,
        );
        assert_eq!(ready.last(), Some(&cache_ready()), "nothing is pending");
        let back = frame(&mut core, &guild_event("GUILD_CREATE", 2, "2"), t0, 0.5);
        assert_eq!(back.len(), 1, "CACHE_READY fires once per READY");
    }

    #[test]
    fn a_bot_without_the_guilds_intent_does_not_wait_for_its_guilds() {
        let guilds = json!([{ "id": "1", "unavailable": true }]);
        let (mut core, t0) = after_hello(45_000);
        core.identified(&json!({ "intents": 33_280 }));
        let ready = frame(&mut core, &bot_ready(guilds.clone()), t0, 0.5);
        assert_eq!(
            ready.last(),
            Some(&cache_ready()),
            "no GUILD_CREATE follows without the GUILDS intent"
        );

        core.identified(&json!({ "intents": 33_281 }));
        let ready = frame(&mut core, &bot_ready(guilds), t0, 0.5);
        assert!(
            !ready.contains(&cache_ready()),
            "GUILDS is back, guild 1 is pending"
        );
    }

    #[test]
    fn a_bot_ready_does_not_wait_for_a_geo_restricted_guild() {
        let (mut core, t0) = after_hello(45_000);
        let ready = frame(
            &mut core,
            &bot_ready(json!([
                { "id": "2", "unavailable": true },
                { "id": "3", "unavailable": true, "geo_restricted": true }
            ])),
            t0,
            0.5,
        );
        assert!(!ready.contains(&cache_ready()), "guild 2 is pending");
        let created = frame(&mut core, &guild_event("GUILD_CREATE", 2, "2"), t0, 0.5);
        assert_eq!(
            created.last(),
            Some(&cache_ready()),
            "a geo-restricted guild never becomes available, so it is not awaited"
        );
    }

    #[test]
    fn a_fresh_ready_replaces_the_pending_guilds() {
        let (mut core, t0) = after_hello(45_000);
        frame(
            &mut core,
            &bot_ready(json!([{ "id": "1", "unavailable": true }])),
            t0,
            0.5,
        );
        let ready = frame(&mut core, &bot_ready(json!([])), t0, 0.5);
        assert_eq!(ready.last(), Some(&cache_ready()));
        let stale = frame(&mut core, &guild_event("GUILD_CREATE", 2, "1"), t0, 0.5);
        assert_eq!(stale.len(), 1, "the earlier READY's pending guild is gone");
    }

    #[test]
    fn hello_resumes_when_a_session_is_held() {
        let (mut core, t0) = after_hello(45_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        core.connection_lost(false);
        let t1 = t0 + ms(10_000);
        core.opened(t1);
        let actions = frame(&mut core, &hello(45_000), t1, 1.0);
        assert_eq!(actions.len(), 1);
        let Action::Send(text) = &actions[0] else {
            panic!("expected RESUME, got {actions:?}")
        };
        let v: Value = serde_json::from_str(text).unwrap();
        assert_eq!(v["op"], 6);
        assert_eq!(v["d"]["session_id"], "sess");
        assert_eq!(v["d"]["seq"], 1);
        assert_eq!(v["d"]["token"], "tok");
        assert_eq!(core.stage(), ConnectionStage::Resuming);
    }

    #[test]
    fn resume_strips_the_token_prefix() {
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "Bot tok".to_string());
        core.opened(t0);
        frame(&mut core, &hello(45_000), t0, 1.0);
        frame(&mut core, &ready("sess"), t0, 0.5);
        core.connection_lost(false);
        core.opened(t0);
        let Action::Send(text) = &frame(&mut core, &hello(45_000), t0, 1.0)[0] else {
            panic!("expected RESUME")
        };
        assert_eq!(
            serde_json::from_str::<Value>(text).unwrap()["d"]["token"],
            "tok"
        );
    }

    #[test]
    fn token_helpers_ignore_leading_whitespace_like_the_http_client() {
        assert!(is_bot_token(" Bot tok"));
        assert_eq!(gateway_token(" Bot tok"), "tok");
        assert_eq!(gateway_token("\tBearer tok"), "tok");
        assert!(
            !is_bot_token("Bearer tok"),
            "only `Bot ` IDENTIFYs as a bot"
        );
        assert_eq!(gateway_token("tok"), "tok");
    }

    #[test]
    fn connection_lost_with_clear_session_forces_identify() {
        let (mut core, t0) = after_hello(45_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        core.connection_lost(true);
        assert!(!core.has_session());
        assert_eq!(core.stage(), ConnectionStage::Disconnected);
        assert_eq!(core.connect_url(), URL);
    }

    #[test]
    fn heartbeat_carries_the_latest_sequence() {
        let (mut core, t0) = after_hello(1_000);
        frame(
            &mut core,
            &dispatch("MESSAGE_CREATE", 42, json!({})),
            t0,
            0.5,
        );
        assert!(core.tick(t0 + ms(999), 0.5).is_empty());
        assert_eq!(
            core.tick(t0 + ms(1_000), 0.5),
            vec![Action::Send(json!({ "op": 1, "d": 42 }).to_string())]
        );
    }

    #[test]
    fn presence_and_member_list_frames_move_the_heartbeat_and_resume_seq() {
        // A client that noted `s` only for some types was replayed every
        // presence and member-list frame it had already handled.
        let (mut core, t0) = after_hello(1_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        let presence = json!({
            "user": { "id": "1" }, "status": "idle", "guild_id": "2",
            "activities": [], "client_status": { "web": "idle" }
        });
        frame(
            &mut core,
            &dispatch("PRESENCE_UPDATE", 2, presence),
            t0,
            0.5,
        );
        assert_eq!(
            core.tick(t0 + ms(1_000), 0.5),
            vec![Action::Send(json!({ "op": 1, "d": 2 }).to_string())]
        );
        let member_list = json!({
            "guild_id": "2", "id": "everyone", "member_count": 3,
            "online_count": 1, "groups": [], "ops": []
        });
        frame(
            &mut core,
            &dispatch("GUILD_MEMBER_LIST_UPDATE", 3, member_list),
            t0 + ms(1_100),
            0.5,
        );
        core.connection_lost(false);
        let t1 = t0 + ms(2_000);
        core.opened(t1);
        let handshake = frame(&mut core, &hello(1_000), t1, 1.0);
        let Action::Send(text) = &handshake[0] else {
            panic!("expected RESUME, got {handshake:?}")
        };
        let resume: Value = serde_json::from_str(text).unwrap();
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["seq"], 3, "the member-list frame's s");
    }

    #[test]
    fn heartbeat_ack_measures_latency() {
        let (mut core, t0) = after_hello(1_000);
        core.tick(t0 + ms(1_000), 0.5);
        frame(&mut core, &ack(), t0 + ms(1_040), 0.5);
        assert_eq!(core.latency(), Some(ms(40)));
    }

    #[test]
    fn acknowledged_heartbeats_keep_the_connection() {
        let (mut core, t0) = after_hello(1_000);
        for beat in 1..=5 {
            let at = t0 + ms(1_000 * beat);
            let actions = core.tick(at, 0.5);
            assert!(sends_op(&actions[0], 1), "beat {beat}: {actions:?}");
            frame(&mut core, &ack(), at + ms(30), 0.5);
        }
    }

    #[test]
    fn heartbeat_request_is_answered_at_once_and_restarts_the_schedule() {
        let (mut core, t0) = after_hello(1_000);
        frame(
            &mut core,
            &dispatch("MESSAGE_CREATE", 7, json!({})),
            t0,
            0.5,
        );
        let actions = frame(
            &mut core,
            &json!({ "op": 1, "d": null }).to_string(),
            t0 + ms(300),
            0.5,
        );
        assert_eq!(
            actions,
            vec![Action::Send(json!({ "op": 1, "d": 7 }).to_string())]
        );
        assert_eq!(core.heartbeat_requests(), 1);
        frame(&mut core, &ack(), t0 + ms(330), 0.5);
        assert_eq!(core.latency(), Some(ms(30)));
        assert_eq!(core.last_ack(), Some(t0 + ms(330)));
        // The beat just sent replaces the one that was due at 1000 ms.
        assert!(core.tick(t0 + ms(1_000), 0.5).is_empty());
        assert!(sends_op(&core.tick(t0 + ms(1_300), 0.5)[0], 1));
    }

    #[test]
    fn heartbeat_request_just_before_a_tick_is_not_a_zombie() {
        let (mut core, t0) = after_hello(1_000);
        assert_eq!(
            frame(
                &mut core,
                &json!({ "op": 1 }).to_string(),
                t0 + ms(990),
                0.5
            )
            .len(),
            1
        );
        // The scheduled tick lands before the ACK of the requested beat can.
        assert!(core.tick(t0 + ms(1_000), 0.5).is_empty());
        frame(&mut core, &ack(), t0 + ms(1_020), 0.5);
        assert!(sends_op(&core.tick(t0 + ms(1_990), 0.5)[0], 1));
    }

    #[test]
    fn heartbeat_request_before_hello_starts_no_schedule() {
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        core.opened(t0);
        let actions = frame(&mut core, &json!({ "op": 1 }).to_string(), t0, 0.5);
        assert_eq!(
            actions,
            vec![Action::Send(json!({ "op": 1, "d": null }).to_string())]
        );
        assert_eq!(core.next_heartbeat, None);
    }

    #[test]
    fn op_7_reconnects_with_a_resume_cause() {
        let (mut core, t0) = after_hello(45_000);
        let actions = frame(&mut core, &json!({ "op": 7 }).to_string(), t0, 0.5);
        assert_eq!(
            actions,
            vec![Action::Reconnect {
                cause: ReconnectCause::Resume,
                kind: DisconnectKind::ReconnectRequest
            }]
        );
    }

    #[test]
    fn read_timeout_is_two_intervals_of_silence_before_hello() {
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        core.opened(t0);
        let timeout = DEFAULT_HEARTBEAT_INTERVAL * 2;
        assert_eq!(core.next_deadline(), Some(t0 + timeout));
        assert!(core.tick(t0 + timeout - ms(1), 0.5).is_empty());
        assert_eq!(
            core.tick(t0 + timeout, 0.5),
            vec![Action::Reconnect {
                cause: ReconnectCause::Failure,
                kind: DisconnectKind::ReadTimeout
            }]
        );
    }

    #[test]
    fn undecodable_frame_is_ignored() {
        let (mut core, t0) = after_hello(45_000);
        assert!(frame(&mut core, "not json", t0, 0.5).is_empty());
    }

    #[test]
    fn hello_interval_is_capped() {
        let (core, t0) = after_hello(10_000_000);
        // First heartbeat is jittered by rand = 1.0, so it lands one capped
        // interval after HELLO.
        assert_eq!(core.next_heartbeat, Some(t0 + MAX_HEARTBEAT_INTERVAL));
    }

    // ── G-1: RESUME goes to READY's resume_gateway_url ──

    #[test]
    fn resume_targets_resume_gateway_url_with_the_base_query() {
        let (mut core, t0) = after_hello(45_000);
        assert_eq!(core.connect_url(), URL);
        frame(&mut core, &ready("sess"), t0, 0.5);
        core.connection_lost(false);
        assert_eq!(
            core.connect_url(),
            "wss://resume.example/?encoding=json&v=9"
        );
    }

    #[test]
    fn a_failed_connect_resumes_through_the_base_url() {
        let (mut core, t0) = after_hello(45_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        core.connection_lost(false);
        core.connecting();
        core.connect_failed();
        assert_eq!(
            core.connect_url(),
            URL,
            "an unreachable resume host is not retried forever"
        );
        core.opened(t0);
        let handshake = frame(&mut core, &hello(45_000), t0, 1.0);
        assert!(sends_op(&handshake[0], 6), "the session is kept");
    }

    #[test]
    fn resume_url_keeps_its_own_query() {
        assert_eq!(
            with_query_of("ws://127.0.0.1:9/?v=10", URL),
            "ws://127.0.0.1:9/?v=10"
        );
        assert_eq!(with_query_of("not a url", URL), "not a url");
    }

    // ── G-2: an unacknowledged heartbeat ends the connection at the next tick ──

    #[test]
    fn unacked_heartbeat_reconnects_at_the_next_tick() {
        let (mut core, t0) = after_hello(1_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        assert!(sends_op(&core.tick(t0 + ms(1_000), 0.5)[0], 1));
        // A dispatch keeps the read timeout away, but no ACK comes.
        frame(
            &mut core,
            &dispatch("TYPING_START", 2, json!({})),
            t0 + ms(1_500),
            0.5,
        );
        assert!(core.tick(t0 + ms(1_999), 0.5).is_empty());
        assert_eq!(
            core.tick(t0 + ms(2_000), 0.5),
            vec![Action::Reconnect {
                cause: ReconnectCause::Failure,
                kind: DisconnectKind::Zombie
            }]
        );
    }

    #[test]
    fn a_slow_ready_is_not_a_zombie() {
        // A jitter draw of 0.0 sends the first beat at HELLO. Its ACK comes
        // only after a READY that takes 53 s to arrive.
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        core.opened(t0);
        frame(&mut core, &hello(41_250), t0, 0.0);
        assert!(sends_op(&core.tick(t0, 0.5)[0], 1), "the first beat");
        let before_ready = core.tick(t0 + ms(41_250), 0.5);
        assert!(
            sends_op(&before_ready[0], 1),
            "an unacknowledged beat before READY must not end the connection: {before_ready:?}"
        );
        frame(&mut core, &ready("sess"), t0 + ms(53_000), 0.5);
        frame(&mut core, &ack(), t0 + ms(53_200), 0.5);
        let after_ready = core.tick(t0 + ms(82_500), 0.5);
        assert!(sends_op(&after_ready[0], 1), "{after_ready:?}");
    }

    #[test]
    fn a_snapshot_seeds_a_fresh_core_that_resumes() {
        let (mut old, t0) = after_hello(45_000);
        assert_eq!(old.session(), None, "no session before READY");
        frame(&mut old, &ready("sess-secret"), t0, 0.5);
        frame(&mut old, &dispatch("MESSAGE_CREATE", 7, json!({})), t0, 0.5);
        let snapshot = old.session().expect("READY opened a session");
        let printed = format!("{snapshot:?}");
        assert!(
            !printed.contains("sess-secret"),
            "Debug printed the session id: {printed}"
        );

        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        core.seed(snapshot);
        assert_eq!(
            core.connect_url(),
            "wss://resume.example/?encoding=json&v=9"
        );
        core.connecting();
        core.opened(t0);
        let handshake = frame(&mut core, &hello(45_000), t0, 1.0);
        let Action::Send(text) = &handshake[0] else {
            panic!("expected RESUME, got {handshake:?}")
        };
        let resume: Value = serde_json::from_str(text).unwrap();
        assert_eq!(resume["op"], 6);
        assert_eq!(resume["d"]["session_id"], "sess-secret");
        assert_eq!(resume["d"]["seq"], 7, "the last sequence received");
    }

    // ── G-4: op 9 reconnects instead of waiting on the reader ──

    #[test]
    fn resumable_op_9_reconnects_and_keeps_the_session() {
        let (mut core, t0) = after_hello(45_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        let actions = frame(
            &mut core,
            &json!({ "op": 9, "d": true }).to_string(),
            t0,
            0.5,
        );
        assert_eq!(
            actions,
            vec![Action::Reconnect {
                cause: ReconnectCause::Resume,
                kind: DisconnectKind::InvalidSession { resumable: true }
            }]
        );
        assert!(core.has_session());
    }

    #[test]
    fn non_resumable_op_9_drops_the_session() {
        let (mut core, t0) = after_hello(45_000);
        frame(&mut core, &ready("sess"), t0, 0.5);
        let actions = frame(
            &mut core,
            &json!({ "op": 9, "d": false }).to_string(),
            t0,
            0.5,
        );
        assert_eq!(
            actions,
            vec![Action::Reconnect {
                cause: ReconnectCause::Identify,
                kind: DisconnectKind::InvalidSession { resumable: false }
            }]
        );
        assert!(!core.has_session());
        assert_eq!(core.connect_url(), URL);
    }

    #[test]
    fn resumable_op_9_without_a_session_identifies() {
        let (mut core, t0) = after_hello(45_000);
        let actions = frame(
            &mut core,
            &json!({ "op": 9, "d": true }).to_string(),
            t0,
            0.5,
        );
        assert_eq!(
            actions,
            vec![Action::Reconnect {
                cause: ReconnectCause::Identify,
                kind: DisconnectKind::InvalidSession { resumable: true }
            }],
            "the kind reports what Discord said; the cause, what the core does"
        );
    }

    // ── G-5: the ladder applies to every cause, and resets only once stable ──

    #[test]
    fn plan_reconnect_table() {
        use ReconnectCause::*;
        let s = Duration::from_secs;
        // (cause, backoff, session_held, rand) -> (wait, next backoff)
        let cases = [
            ((Resume, s(1), true, 0.5), (FAST_RECONNECT, s(2))),
            ((Resume, s(2), true, 0.5), (s(2), s(4))),
            ((Resume, s(1), false, 0.5), (s(1), s(2))),
            ((Identify, s(1), false, 0.0), (s(1), s(2))),
            ((Identify, s(1), false, 1.0), (s(5), s(2))),
            ((Identify, s(1), false, 0.5), (s(3), s(2))),
            ((Identify, s(16), false, 0.5), (s(16), s(32))),
            ((Failure, s(1), true, 0.5), (s(1), s(2))),
            ((Failure, s(60), true, 0.5), (s(60), s(60))),
            ((Failure, s(40), true, 0.5), (s(40), s(60))),
        ];
        for ((cause, backoff, held, rand), want) in cases {
            assert_eq!(
                plan_reconnect(cause, backoff, held, rand),
                want,
                "{cause:?} {backoff:?} {held} {rand}"
            );
        }
    }

    /// One connection that IDENTIFYs, reaches READY, and is closed with a
    /// session-ending code before any heartbeat is acknowledged.
    fn ready_then_close(core: &mut GatewayCore, at: Instant) -> Duration {
        core.opened(at);
        frame(core, &hello(45_000), at, 1.0);
        frame(core, &ready("sess"), at, 0.5);
        core.connection_lost(true);
        core.reconnect_delay(ReconnectCause::Identify, 0.0, plan_reconnect)
    }

    #[test]
    fn ready_then_close_loop_climbs_the_ladder() {
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        let waits: Vec<u64> = (0..8)
            .map(|_| ready_then_close(&mut core, t0).as_secs())
            .collect();
        assert_eq!(waits, [1, 2, 4, 8, 16, 32, 60, 60]);
    }

    #[test]
    fn first_ack_after_going_live_resets_the_ladder() {
        let t0 = Instant::now();
        let mut core = GatewayCore::new(URL.to_string(), "tok".to_string());
        for _ in 0..4 {
            ready_then_close(&mut core, t0);
        }
        core.opened(t0);
        frame(&mut core, &hello(1_000), t0, 1.0);
        // An ACK before READY does not count.
        core.tick(t0 + ms(1_000), 0.5);
        frame(&mut core, &ack(), t0 + ms(1_010), 0.5);
        frame(&mut core, &ready("sess"), t0 + ms(1_020), 0.5);
        core.connection_lost(false);
        assert_eq!(
            core.reconnect_delay(ReconnectCause::Failure, 0.5, plan_reconnect),
            Duration::from_secs(16)
        );

        core.opened(t0);
        frame(&mut core, &hello(1_000), t0, 1.0);
        frame(&mut core, &dispatch("RESUMED", 2, json!({})), t0, 0.5);
        core.tick(t0 + ms(1_000), 0.5);
        frame(&mut core, &ack(), t0 + ms(1_010), 0.5);
        core.connection_lost(false);
        assert_eq!(
            core.reconnect_delay(ReconnectCause::Resume, 0.5, plan_reconnect),
            FAST_RECONNECT
        );
    }
}
