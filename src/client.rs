//! HTTP client for Discord API requests

use std::{
    collections::{HashMap, VecDeque},
    hash::DefaultHasher,
    sync::Arc,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use reqwest::{header, Client, Method, Response, StatusCode};
use serde::{de::DeserializeOwned, Serialize};
use tokio::sync::RwLock;
use tracing::{debug, error, warn};

use crate::error::{redact_url_token, DiscordError, Result};

/// Discord REST API version. v9 has been deprecated for several Discord
/// surfaces (profile, pinned-messages v2, etc.); v10 is the current stable
/// release. `cli/auth/mod.rs::validate_token` uses raw reqwest with the
/// same `/api/v10` path — keep them in sync if bumping.
pub const API_BASE: &str = "https://discord.com/api/v10";
const DEFAULT_RETRY_COUNT: u32 = 5;
const MAX_RETRY_AFTER_SECONDS: u64 = 30;
/// The whole of a JSON request, from connecting until its answer is read.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// The slowest upload a `post_multipart` is given time for, in bytes per
/// second (about 128 kbit/s).
const MIN_UPLOAD_RATE: u64 = 16 * 1024;
/// The whole of a `get_bytes` download or a `post_raw_multipart` upload.
// shortcut: a fixed allowance because their size is unknown up front; scale
// it if a caller needs to move more than about 10 MB over a slow link.
const TRANSFER_TIMEOUT: Duration = Duration::from_secs(10 * 60);

/// When the client may send a request again after an attempt failed.
///
/// A request that Discord already carried out is carried out again when it is
/// re-sent: a message is posted twice, a slash command fires twice. After a 429
/// Discord has carried out nothing, so waiting and sending again is safe. After
/// a 5xx or a transport failure (a timeout, a reset connection) nobody knows
/// whether it did, and re-sending a POST there is how one message becomes two.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ResendPolicy {
    /// The default. A 429 is waited out and the request sent again, whatever
    /// its method. After a 5xx or a transport failure only an idempotent method
    /// (GET, HEAD, OPTIONS, PUT, DELETE) is sent again; a POST or a PATCH
    /// returns the error.
    #[default]
    IdempotentOnly,
    /// Nothing is ever sent twice. A 429 returns [`DiscordError::RateLimited`]
    /// (the bucket is still recorded, so the next request to it waits for the
    /// reset); a 5xx or a transport failure returns its error. For an embedder
    /// that owns its retry decisions.
    Never,
}

impl ResendPolicy {
    /// Whether a request answered 429 is waited out and sent again.
    pub fn resends_after_rate_limit(self) -> bool {
        matches!(self, Self::IdempotentOnly)
    }

    /// Whether a request whose outcome is unknown (a 5xx, a transport
    /// failure) is sent again.
    pub fn resends_after_unknown_outcome(self, method: &Method) -> bool {
        matches!(self, Self::IdempotentOnly) && is_idempotent(method)
    }
}

/// HTTP's idempotent methods: sending one twice has the effect of sending it
/// once.
fn is_idempotent(method: &Method) -> bool {
    matches!(
        *method,
        Method::GET | Method::HEAD | Method::OPTIONS | Method::PUT | Method::DELETE
    )
}

/// Whether the path of `endpoint` has a `.` or `..` segment.
///
/// Route paths interpolate caller strings (webhook and interaction tokens,
/// invite codes, CLI arguments), and URL parsing resolves dot segments, so a
/// token of `x/../../../channels/2/messages` would turn an unauthenticated
/// webhook call into `POST channels/2/messages` sent with the user's token.
/// No Discord route has a dot segment, so the client refuses any path that
/// does. The check follows the WHATWG parser `reqwest` uses: surrounding
/// spaces and control characters are trimmed, tab and newline are dropped,
/// `\` separates segments like `/`, and `%2e` is a dot.
fn has_dot_segment(endpoint: &str) -> bool {
    let cleaned: String = endpoint
        .trim_matches(|c: char| c <= ' ')
        .chars()
        .filter(|c| !matches!(c, '\t' | '\n' | '\r'))
        .collect();
    let path = cleaned.split(['?', '#']).next().unwrap_or_default();
    path.split(['/', '\\']).any(|segment| {
        let segment = segment.to_ascii_lowercase().replace("%2e", ".");
        segment == "." || segment == ".."
    })
}

/// Read a response body as `T`. An empty body (a 204, or a 200 with nothing in
/// it) reads as JSON `null`, so `()` and `Option<_>` accept it: Discord answers
/// a pin, a reaction or a thread join with 204, and parsing the empty string
/// failed every one of them after Discord had carried it out.
fn parse_body<T: DeserializeOwned>(text: &str) -> Result<T> {
    let json = if text.trim().is_empty() { "null" } else { text };
    serde_json::from_str(json).map_err(|e| {
        error!(error = %e, body_len = text.len(), "Failed to parse response");
        DiscordError::Json(e)
    })
}

/// A header holding a number of seconds. `None` when it is missing or not a
/// finite number: `f64` parsing accepts `NaN` and `inf`, which panic in
/// `Duration`.
fn header_secs(headers: &header::HeaderMap, name: &str) -> Option<f64> {
    let secs = headers.get(name)?.to_str().ok()?.parse::<f64>().ok()?;
    secs.is_finite().then_some(secs)
}

/// `secs` from now, or `None` for a time an `Instant` cannot hold. A time
/// already past is now.
fn deadline_after(secs: f64) -> Option<Instant> {
    Instant::now().checked_add(Duration::try_from_secs_f64(secs.max(0.0)).ok()?)
}

/// When the bucket of a response resets, on the monotonic clock.
///
/// `X-RateLimit-Reset-After` counts from now. `X-RateLimit-Reset` is an epoch
/// time on Discord's clock, so it is read against the local clock only when
/// Reset-After is missing: a clock 10 minutes slow would add 10 minutes to
/// every wait.
fn reset_deadline(headers: &header::HeaderMap) -> Option<Instant> {
    let secs = match header_secs(headers, "x-ratelimit-reset-after") {
        Some(after) => after,
        None => {
            let now = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap_or_default()
                .as_secs_f64();
            header_secs(headers, "x-ratelimit-reset")? - now
        }
    };
    deadline_after(secs)
}

/// Discord's JSON error `code` and `message` from an error body.
fn discord_error_fields(body: &str) -> (Option<u64>, Option<String>) {
    let Ok(json) = serde_json::from_str::<serde_json::Value>(body) else {
        return (None, None);
    };
    let message = json["message"].as_str().map(str::to_string);
    (json["code"].as_u64(), message)
}

/// A 404 as [`DiscordError::NotFound`].
///
/// The resource is the one Discord's JSON error code names, and its id the
/// route segment after that resource's collection, so `channels/1/messages/2`
/// answered 10008 "Unknown Message" is message 2, not channel 2. The URL alone
/// cannot tell which of the ids in it Discord did not find.
fn not_found(url: &str, body: &str) -> DiscordError {
    let (code, message) = discord_error_fields(body);
    let (resource_type, collection) = match code {
        Some(10003) => ("channel", Some("channels")),
        Some(10004) => ("guild", Some("guilds")),
        Some(10006) => ("invite", Some("invites")),
        Some(10007) => ("member", Some("members")),
        Some(10008) => ("message", Some("messages")),
        Some(10011) => ("role", Some("roles")),
        Some(10013) => ("user", Some("users")),
        Some(10014) => ("emoji", Some("emojis")),
        Some(10015) => ("webhook", Some("webhooks")),
        Some(10026) => ("ban", Some("bans")),
        Some(10060) => ("sticker", Some("stickers")),
        _ => ("resource", None),
    };
    let path = url.split(['?', '#']).next().unwrap_or_default();
    let segments: Vec<&str> = path.split('/').collect();
    let id = collection.and_then(|collection| {
        segments.windows(2).rev().find_map(|pair| match pair {
            [name, id] if *name == collection => Some(*id),
            _ => None,
        })
    });
    DiscordError::NotFound {
        resource_type: resource_type.to_string(),
        id: id.unwrap_or("unknown").to_string(),
        code,
        message: message.unwrap_or_else(|| "Not Found".to_string()),
    }
}

/// The error for a non-2xx answer other than a 429.
fn status_error(status: StatusCode, url: &str, body: String) -> DiscordError {
    if body.contains("verify your account") {
        return DiscordError::VerificationRequired;
    }
    if body.contains("captcha_key") {
        let service = serde_json::from_str::<serde_json::Value>(&body)
            .ok()
            .and_then(|v| v["captcha_service"].as_str().map(|s| s.to_string()))
            .unwrap_or_else(|| "unknown".to_string());
        return DiscordError::CaptchaRequired { service };
    }
    match status {
        StatusCode::UNAUTHORIZED => {
            if body.contains("401: Unauthorized") || body.contains("token") {
                warn!(discord.body = %body, "Mapped 401 -> InvalidToken");
                DiscordError::InvalidToken
            } else {
                warn!(discord.body = %body, "Mapped 401 -> AuthenticationFailed");
                DiscordError::AuthenticationFailed
            }
        }
        StatusCode::FORBIDDEN => {
            let (code, message) = discord_error_fields(&body);
            DiscordError::PermissionDenied {
                permission: message.unwrap_or_else(|| "unknown".to_string()),
                code,
            }
        }
        StatusCode::NOT_FOUND => not_found(url, &body),
        StatusCode::BAD_REQUEST => DiscordError::InvalidRequest(body),
        _ => {
            error!(status = %status, error_body = %body, "HTTP error");
            if status.is_server_error() {
                DiscordError::ServiceError {
                    status: status.as_u16(),
                    body,
                }
            } else {
                DiscordError::UnexpectedStatusCode {
                    status: status.as_u16(),
                    body,
                }
            }
        }
    }
}

/// The credential a request is sent with. Shared by every clone of a client
/// and replaced whole, so one request never mixes an old token with new
/// headers.
struct Credentials {
    token: String,
    headers: HashMap<String, String>,
}

/// Cloudflare's invalid-request window (Discord docs: 10,000 in 10 minutes).
const INVALID_REQUEST_WINDOW: Duration = Duration::from_secs(10 * 60);
/// First soft warning threshold — caller still has plenty of headroom.
const INVALID_REQUEST_WARN_THRESHOLD: usize = 7000;
/// Hard danger threshold — IP ban is imminent.
const INVALID_REQUEST_ERROR_THRESHOLD: usize = 9500;

/// Sliding-window counter of "invalid" Discord responses (401/403/429).
///
/// Cloudflare temporarily IP-bans clients (error 1015) once they exceed
/// 10,000 invalid responses in any 10-minute window. We prune older entries
/// on every insert and emit `tracing` events when the count crosses the
/// configured warn / error thresholds.
#[derive(Clone, Default)]
pub struct InvalidRequestTracker {
    inner: Arc<RwLock<VecDeque<Instant>>>,
}

impl InvalidRequestTracker {
    /// Record a new invalid response (401/403/429) and prune entries older
    /// than `INVALID_REQUEST_WINDOW`. Returns the post-prune count or
    /// returns an error if the threshold is exceeded.
    pub async fn record(&self) -> std::result::Result<usize, DiscordError> {
        let now = Instant::now();
        let mut guard = self.inner.write().await;
        // Prune entries older than the sliding window.
        while let Some(&front) = guard.front() {
            if now.duration_since(front) > INVALID_REQUEST_WINDOW {
                guard.pop_front();
            } else {
                break;
            }
        }
        guard.push_back(now);
        let count = guard.len();
        drop(guard); // Release lock before any logging or error handling

        if count >= INVALID_REQUEST_ERROR_THRESHOLD {
            tracing::error!(
                invalid_request_count = count,
                "invalid-request budget critical: Cloudflare 1015 IP ban imminent (>= {})",
                INVALID_REQUEST_ERROR_THRESHOLD
            );
            return Err(DiscordError::InvalidRequestThresholdReached { count });
        } else if count >= INVALID_REQUEST_WARN_THRESHOLD {
            tracing::warn!(
                invalid_request_count = count,
                "invalid-request budget elevated (>= {})",
                INVALID_REQUEST_WARN_THRESHOLD
            );
        }
        Ok(count)
    }

    /// Current count of invalid responses in the active 10-minute window.
    /// Performs a prune so callers see a fresh value.
    pub async fn count(&self) -> usize {
        let now = Instant::now();
        let mut guard = self.inner.write().await;
        while let Some(&front) = guard.front() {
            if now.duration_since(front) > INVALID_REQUEST_WINDOW {
                guard.pop_front();
            } else {
                break;
            }
        }
        guard.len()
    }
}

#[derive(Debug, Clone)]
pub struct RatelimitInfo {
    pub timeout: std::time::Duration,
    pub limit: u64,
    pub method: reqwest::Method,
    /// The request path, with a webhook or interaction token replaced by
    /// `:token`.
    pub path: String,
    pub global: bool,
}

struct RateLimitInfo {
    retry_after: f64,
    bucket: Option<String>,
    global: bool,
    scope: Option<String>,
}

impl RateLimitInfo {
    fn into_error(self) -> DiscordError {
        DiscordError::RateLimited {
            retry_after: self.retry_after,
            bucket: self.bucket,
            global: self.global,
            scope: self.scope,
        }
    }
}

#[derive(Debug, Clone)]
pub struct RatelimitingBucket {
    pub remaining: u64,
    pub limit: u64,
    /// When the bucket resets, on this machine's monotonic clock. Taken from
    /// `X-RateLimit-Reset-After`, so a local clock that differs from
    /// Discord's does not change the wait.
    pub reset_at: Instant,
}

#[derive(Clone, Default)]
pub struct Ratelimit {
    pub buckets: std::sync::Arc<dashmap::DashMap<String, RatelimitingBucket>>,
    pub callback: Option<std::sync::Arc<dyn Fn(RatelimitInfo) + Send + Sync>>,
    pub global: std::sync::Arc<tokio::sync::Mutex<()>>,
}

impl Ratelimit {
    pub fn get_route_key(method: &Method, endpoint: &str) -> String {
        let path = if let Some(stripped) = endpoint.split("/api/v10/").nth(1) {
            stripped
        } else {
            endpoint.trim_start_matches('/')
        };

        let path = path.split('?').next().unwrap_or(path);
        let parts: Vec<&str> = path.split('/').collect();
        let mut route = String::from(method.as_str());

        if parts.is_empty() {
            return route;
        }

        let mut iter = parts.iter().peekable();
        while let Some(&part) = iter.next() {
            route.push('/');
            match part {
                "channels" | "guilds" => {
                    route.push_str(part);
                    if let Some(&id) = iter.next() {
                        route.push('/');
                        route.push_str(id);
                    }
                }
                "webhooks" | "interactions" => {
                    route.push_str(part);
                    if let Some(&id) = iter.next() {
                        route.push('/');
                        route.push_str(id);
                    }
                    // Discord limits a webhook per id and token, and an
                    // interaction follow-up's webhook id is the application's,
                    // so the token tells buckets apart. The key keeps a hash
                    // of it, not the credential.
                    if let Some(&token) = iter.next() {
                        use std::hash::{Hash, Hasher};
                        let mut hasher = DefaultHasher::new();
                        token.hash(&mut hasher);
                        route.push_str(&format!("/#{:016x}", hasher.finish()));
                    }
                }
                _ => {
                    // Normalize ANY all-digit segment to `{id}` so per-route
                    // rate-limit buckets aren't fragmented by short numeric
                    // path params (e.g. positions, answer ids). The old
                    // `len() > 10` snowflake heuristic missed those.
                    if !part.is_empty() && part.chars().all(|c| c.is_ascii_digit()) {
                        route.push_str("{id}");
                    } else {
                        route.push_str(part);
                    }
                }
            }
        }

        route
    }

    /// Wait for the bucket of `route_key` when the last answer left it at
    /// zero. A reset more than `MAX_RETRY_AFTER_SECONDS` away is returned as
    /// [`DiscordError::RateLimited`] without sending, as a 429 that long is:
    /// the wait is the caller's to schedule, not a silent hang.
    ///
    /// A request that may go takes one of the bucket's `remaining` slots, so
    /// concurrent requests on one bucket wait once the slots the last answer
    /// reported are taken, not only after a 429. Once the reset has passed
    /// the bucket is not counted until the next answer refreshes it.
    pub async fn pre_hook(&self, method: &Method, endpoint: &str, route_key: &str) -> Result<()> {
        let wait = self.buckets.get_mut(route_key).and_then(|mut bucket| {
            let wait = bucket.reset_at.checked_duration_since(Instant::now())?;
            if wait.is_zero() {
                return None;
            }
            if bucket.remaining > 0 {
                bucket.remaining -= 1;
                return None;
            }
            Some((wait, bucket.limit))
        });
        let Some((wait, limit)) = wait else {
            return Ok(());
        };
        if wait > Duration::from_secs(MAX_RETRY_AFTER_SECONDS) {
            return Err(DiscordError::RateLimited {
                retry_after: wait.as_secs_f64(),
                bucket: None,
                global: false,
                scope: None,
            });
        }
        debug!(
            "Preemptive rate limit hit for {}, waiting {:.3}s",
            redact_url_token(route_key),
            wait.as_secs_f64()
        );
        if let Some(cb) = &self.callback {
            cb(RatelimitInfo {
                timeout: wait,
                limit,
                method: method.clone(),
                path: redact_url_token(endpoint),
                global: false,
            });
        }
        tokio::time::sleep(wait).await;
        Ok(())
    }

    pub fn post_hook(&self, route_key: &str, headers: &reqwest::header::HeaderMap) {
        let remaining = headers
            .get("x-ratelimit-remaining")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        let limit = headers
            .get("x-ratelimit-limit")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok());

        if let (Some(remaining), Some(limit), Some(reset_at)) =
            (remaining, limit, reset_deadline(headers))
        {
            self.store(
                route_key,
                RatelimitingBucket {
                    remaining,
                    limit,
                    reset_at,
                },
            );
        }
    }

    /// Seed/refresh the bucket cache when Discord returns a 429.
    ///
    /// 429 responses still carry the standard `X-RateLimit-*` headers; we
    /// want future `pre_hook` calls to honour the new reset so they back off
    /// proactively rather than re-spamming the bucket. If
    /// `X-RateLimit-Remaining` is missing (typical on 429), force it to 0
    /// so `pre_hook` will sleep until reset. Without a reset header the
    /// bucket resets `fallback_retry_after` seconds from now.
    pub fn record_429(
        &self,
        route_key: &str,
        headers: &reqwest::header::HeaderMap,
        fallback_retry_after: f64,
    ) {
        let remaining = headers
            .get("x-ratelimit-remaining")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or(0);

        let limit = headers
            .get("x-ratelimit-limit")
            .and_then(|h| h.to_str().ok())
            .and_then(|s| s.parse::<u64>().ok())
            .unwrap_or_else(|| self.buckets.get(route_key).map(|b| b.limit).unwrap_or(0));

        // A reset too far off for an `Instant` is not recorded: the next
        // request is answered 429 again, which is returned, not waited out.
        let Some(reset_at) =
            reset_deadline(headers).or_else(|| deadline_after(fallback_retry_after))
        else {
            return;
        };
        self.store(
            route_key,
            RatelimitingBucket {
                remaining,
                limit,
                reset_at,
            },
        );
    }

    /// Record `bucket` for `route_key`, first dropping every bucket whose
    /// reset has passed. `pre_hook` ignores those, and keys hold per-emoji
    /// and per-token segments, so without this the map keeps an entry for
    /// every route the client ever used.
    fn store(&self, route_key: &str, bucket: RatelimitingBucket) {
        let now = Instant::now();
        self.buckets.retain(|_, b| b.reset_at > now);
        self.buckets.insert(route_key.to_string(), bucket);
    }
}

/// HTTP client for making Discord API requests
#[derive(Clone)]
pub struct DiscordHttpClient {
    client: Client,
    /// The token and the extra headers, replaceable while the client is in
    /// use ([`Self::set_token`], [`Self::replace_headers`]).
    credentials: Arc<std::sync::RwLock<Arc<Credentials>>>,
    /// Where relative routes are sent. [`API_BASE`] unless
    /// [`Self::with_api_base`] says otherwise.
    api_base: Arc<str>,
    resend: ResendPolicy,
    ratelimit: Ratelimit,
    ratelimiter_disabled: bool,
    /// Optional base64-encoded super-properties string mirrored from the
    /// gateway IDENTIFY payload. When set, every REST request carries an
    /// `X-Super-Properties` header so HTTP fingerprinting matches the
    /// concurrent gateway connection.
    super_properties_b64: Option<String>,
    /// Discord's `X-Discord-Locale` header (default: `en-US`).
    discord_locale: Option<String>,
    /// Discord's `X-Discord-Timezone` header (e.g. `America/Los_Angeles`).
    discord_timezone: Option<String>,
    /// Sliding-window invalid-request counter (Cloudflare 1015 protection).
    invalid_requests: InvalidRequestTracker,
}

impl DiscordHttpClient {
    /// The `reqwest` client every constructor shares.
    ///
    /// # Panics
    ///
    /// When `proxy` is not a valid proxy URL: sending directly instead would
    /// show this machine's address to a caller who asked to hide it.
    fn build_client(proxy: Option<&str>) -> Client {
        let mut builder = Client::builder().timeout(REQUEST_TIMEOUT).pool_max_idle_per_host(10).pool_idle_timeout(Duration::from_secs(90)).tcp_keepalive(Duration::from_secs(60)).tcp_nodelay(true).user_agent("Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/120.0.0.0 Safari/537.36").http1_only();
        if let Some(proxy_url) = proxy {
            // The URL is left out of the message: it may hold a password.
            let proxy = reqwest::Proxy::all(proxy_url)
                .unwrap_or_else(|_| panic!("the proxy URL is not a valid URL"));
            builder = builder.proxy(proxy);
        }
        builder
            .build()
            .unwrap_or_else(|e| panic!("Failed to create HTTP client: {}", e))
    }

    /// Create a new Discord HTTP client with a token.
    ///
    /// # Panics
    ///
    /// When `proxy` is not a valid proxy URL.
    /// [`DiscordUserBuilder::proxy`](crate::DiscordUserBuilder::proxy) checks
    /// it and returns an error instead.
    pub fn new(
        token: impl Into<String>,
        proxy: Option<String>,
        ratelimiter_disabled: bool,
    ) -> Self {
        let client = Self::build_client(proxy.as_deref());

        Self {
            client,
            credentials: Arc::new(std::sync::RwLock::new(Arc::new(Credentials {
                token: token.into(),
                headers: HashMap::new(),
            }))),
            api_base: Arc::from(API_BASE),
            resend: ResendPolicy::default(),
            ratelimit: Ratelimit::default(),
            ratelimiter_disabled,
            super_properties_b64: None,
            discord_locale: Some("en-US".to_string()),
            discord_timezone: None,
            invalid_requests: InvalidRequestTracker::default(),
        }
    }

    /// Create a new Discord HTTP client with custom headers.
    ///
    /// # Panics
    ///
    /// When `proxy` is not a valid proxy URL.
    pub fn with_headers(
        headers: HashMap<String, String>,
        proxy: Option<String>,
        ratelimiter_disabled: bool,
    ) -> Option<Self> {
        let token = headers
            .iter()
            .find(|(k, _)| k.to_lowercase() == "authorization")
            .map(|(_, v)| v.clone())?;

        let client = Self::build_client(proxy.as_deref());

        Some(Self {
            client,
            credentials: Arc::new(std::sync::RwLock::new(Arc::new(Credentials {
                token,
                headers,
            }))),
            api_base: Arc::from(API_BASE),
            resend: ResendPolicy::default(),
            ratelimit: Ratelimit::default(),
            ratelimiter_disabled,
            super_properties_b64: None,
            discord_locale: Some("en-US".to_string()),
            discord_timezone: None,
            invalid_requests: InvalidRequestTracker::default(),
        })
    }

    /// Set the base64-encoded super-properties string mirrored from the
    /// gateway IDENTIFY payload. Discord considers a session more "real"
    /// when REST and gateway agree, so this value should match what the
    /// gateway sends in the IDENTIFY `properties` field. Unset by default;
    /// `DiscordUserBuilder::super_properties` sets it for a `DiscordUser`.
    pub fn set_super_properties_b64(&mut self, value: Option<String>) {
        self.super_properties_b64 = value;
    }

    /// Configure the `X-Discord-Locale` header (e.g. `en-US`). Pass `None`
    /// to suppress it.
    pub fn set_discord_locale(&mut self, locale: Option<String>) {
        self.discord_locale = locale;
    }

    /// Configure the `X-Discord-Timezone` header (e.g.
    /// `America/Los_Angeles`). Pass `None` to suppress it.
    pub fn set_discord_timezone(&mut self, tz: Option<String>) {
        self.discord_timezone = tz;
    }

    /// Current count of invalid responses (HTTP 401/403/429) recorded in
    /// the active 10-minute Cloudflare window. Use this to back off
    /// voluntarily before Cloudflare returns error 1015.
    ///
    /// The check is async because it acquires a write lock to prune stale
    /// entries first; reading a stale snapshot would defeat the purpose of
    /// the sliding window.
    pub async fn invalid_request_count(&self) -> usize {
        self.invalid_requests.count().await
    }

    /// The token requests are sent with now.
    pub fn token(&self) -> String {
        self.credentials().token.clone()
    }

    /// The credential as it stands. A request takes one snapshot per attempt.
    fn credentials(&self) -> Arc<Credentials> {
        Arc::clone(
            &self
                .credentials
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner()),
        )
    }

    fn store_credentials(&self, next: Credentials) {
        *self
            .credentials
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(next);
    }

    /// Replace the token for every later request, on this client and every
    /// clone of it. The extra headers are kept. The rate-limit buckets are
    /// kept too, which is the point of replacing the token rather than
    /// building a new client.
    pub fn set_token(&self, token: impl Into<String>) {
        let headers = self.credentials().headers.clone();
        self.store_credentials(Credentials {
            token: token.into(),
            headers,
        });
    }

    /// Replace the extra headers and the token together, as
    /// [`Self::with_headers`] reads them: the `authorization` entry (any
    /// case) is the token. Returns `false` and changes nothing when there is
    /// no `authorization` entry.
    pub fn replace_headers(&self, headers: HashMap<String, String>) -> bool {
        let Some(token) = headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("authorization"))
            .map(|(_, v)| v.clone())
        else {
            return false;
        };
        self.store_credentials(Credentials { token, headers });
        true
    }

    /// Send relative routes to `base` instead of [`API_BASE`]: a stand-in
    /// server in a test, or a recording proxy. A route that is already an
    /// absolute URL is sent where it says.
    pub fn with_api_base(mut self, base: impl Into<String>) -> Self {
        self.api_base = Arc::from(base.into().trim_end_matches('/'));
        self
    }

    /// Where relative routes are sent.
    pub fn api_base(&self) -> &str {
        &self.api_base
    }

    /// The underlying `reqwest` client, with the proxy and user agent this
    /// client was built with.
    pub(crate) fn reqwest_client(&self) -> &Client {
        &self.client
    }

    /// Choose when a failed request may be sent again. See [`ResendPolicy`].
    pub fn with_resend_policy(mut self, policy: ResendPolicy) -> Self {
        self.resend = policy;
        self
    }

    /// The policy in force. See [`ResendPolicy`].
    pub fn resend_policy(&self) -> ResendPolicy {
        self.resend
    }

    fn url_for(&self, endpoint: &str) -> Result<String> {
        if has_dot_segment(endpoint) {
            // The path is left out of the error: it may hold a webhook token.
            return Err(DiscordError::InvalidRequest(
                "route path has a `.` or `..` segment".to_string(),
            ));
        }
        Ok(if endpoint.starts_with("http") {
            endpoint.to_string()
        } else {
            format!("{}/{}", self.api_base, endpoint.trim_start_matches('/'))
        })
    }

    /// The extra headers, minus the token (sent by
    /// [`Self::apply_common_headers`]). A multipart body names its own content
    /// type with its boundary, so a configured `content-type` is left out there.
    fn apply_custom_headers(
        request: reqwest::RequestBuilder,
        creds: &Credentials,
        multipart: bool,
    ) -> reqwest::RequestBuilder {
        let mut request = request;
        for (key, value) in &creds.headers {
            if key.eq_ignore_ascii_case("authorization")
                || (multipart && key.eq_ignore_ascii_case("content-type"))
            {
                continue;
            }
            request = request.header(key.as_str(), value.as_str());
        }
        request
    }

    /// Returns `true` when the configured token represents a Discord
    /// **application identity** — either a real bot token
    /// (`Authorization: Bot <token>`) or an OAuth2 access token
    /// (`Authorization: Bearer <token>`). Returns `false` for
    /// user-account self-bot tokens (bare token, no prefix).
    ///
    /// Operations that send body fields specific to the user-account
    /// identity (e.g. the `mobile_network_type` mobile-client fingerprint)
    /// use this hook to omit those fields under application identities —
    /// Discord's bot/OAuth2 endpoints reject them with HTTP 403 code
    /// 40333 "internal network error".
    pub fn is_application_token(&self) -> bool {
        is_application_token(&self.credentials().token)
    }

    /// Set a callback to execute when rate limited
    pub fn set_ratelimit_callback(
        &mut self,
        callback: std::sync::Arc<dyn Fn(RatelimitInfo) + Send + Sync>,
    ) {
        self.ratelimit.callback = Some(callback);
    }

    /// Make a GET request
    pub async fn get<T: DeserializeOwned>(&self, route: crate::route::Route<'_>) -> Result<T> {
        self.request(Method::GET, route, None::<()>).await
    }

    /// Make a POST request
    pub async fn post<T: DeserializeOwned, B: Serialize>(
        &self,
        route: crate::route::Route<'_>,
        body: B,
    ) -> Result<T> {
        self.request(Method::POST, route, Some(body)).await
    }

    /// Make a PATCH request
    pub async fn patch<T: DeserializeOwned, B: Serialize>(
        &self,
        route: crate::route::Route<'_>,
        body: B,
    ) -> Result<T> {
        self.request(Method::PATCH, route, Some(body)).await
    }

    /// Make a PUT request
    pub async fn put<T: DeserializeOwned, B: Serialize>(
        &self,
        route: crate::route::Route<'_>,
        body: B,
    ) -> Result<T> {
        self.request(Method::PUT, route, Some(body)).await
    }

    /// Make a DELETE request
    pub async fn delete(&self, route: crate::route::Route<'_>) -> Result<()> {
        self.request_no_response(Method::DELETE, route, None::<()>)
            .await
    }

    /// Make a DELETE request and deserialize the response body.
    pub async fn delete_with_response<T: DeserializeOwned>(
        &self,
        route: crate::route::Route<'_>,
    ) -> Result<T> {
        self.request(Method::DELETE, route, None::<()>).await
    }

    /// Make a POST request with no body and no response body (e.g. typing
    /// indicator)
    pub async fn post_empty(&self, route: crate::route::Route<'_>) -> Result<()> {
        self.request_no_response(Method::POST, route, None::<()>)
            .await
    }

    /// Make a PUT request with no body and no response body (e.g. add
    /// reaction — `PUT /channels/{c}/messages/{m}/reactions/{e}/@me` returns
    /// 204 with no payload).
    pub async fn put_empty(&self, route: crate::route::Route<'_>) -> Result<()> {
        self.request_no_response(Method::PUT, route, None::<()>)
            .await
    }

    /// Make a POST request with a body but discard the response body.
    pub async fn post_no_response<B: Serialize>(
        &self,
        route: crate::route::Route<'_>,
        body: B,
    ) -> Result<()> {
        self.request_no_response(Method::POST, route, Some(body))
            .await
    }

    /// Make a PATCH request with a body but discard the response body.
    pub async fn patch_no_response<B: Serialize>(
        &self,
        route: crate::route::Route<'_>,
        body: B,
    ) -> Result<()> {
        self.request_no_response(Method::PATCH, route, Some(body))
            .await
    }

    /// Make a POST request with custom Referer header
    pub async fn post_with_referer<T: DeserializeOwned, B: Serialize>(
        &self,
        route: crate::route::Route<'_>,
        body: B,
        referer: &str,
    ) -> Result<T> {
        self.request_with_referer(Method::POST, route, Some(body), Some(referer))
            .await
    }

    /// POST a multipart message with file attachments.
    ///
    /// `payload_json` carries the message body (content, embeds, etc.).
    /// Each attachment is sent as a `files[N]` part.
    pub async fn post_multipart<T: DeserializeOwned>(
        &self,
        route: crate::route::Route<'_>,
        payload_json: serde_json::Value,
        attachments: Vec<crate::types::CreateAttachment>,
    ) -> Result<T> {
        use reqwest::multipart::{Form, Part};

        let path_cow = route.path();
        let endpoint = path_cow.as_ref();
        let url = self.url_for(endpoint)?;
        let route_key = Ratelimit::get_route_key(&Method::POST, endpoint);
        // Time for the whole upload at `MIN_UPLOAD_RATE`, not the 30 s of a
        // JSON request, which a 10 MB file on a 2 Mbit/s uplink never made.
        let upload_bytes: usize = attachments.iter().map(|att| att.data.len()).sum();
        let timeout = REQUEST_TIMEOUT + Duration::from_secs(upload_bytes as u64 / MIN_UPLOAD_RATE);

        for attempt in 0..DEFAULT_RETRY_COUNT {
            if !self.ratelimiter_disabled {
                drop(self.ratelimit.global.lock().await);
                self.ratelimit
                    .pre_hook(&Method::POST, endpoint, &route_key)
                    .await?;
            }

            let mut form = Form::new().part(
                "payload_json",
                Part::text(payload_json.to_string())
                    .mime_str("application/json")
                    .unwrap_or_else(|_| Part::text(payload_json.to_string())),
            );

            for (i, att) in attachments.iter().enumerate() {
                let part = Part::bytes(att.data.clone())
                    .file_name(att.filename.clone())
                    .mime_str(&att.mime_type)
                    .unwrap_or_else(|_| {
                        Part::bytes(att.data.clone()).file_name(att.filename.clone())
                    });
                form = form.part(format!("files[{}]", i), part);
            }

            let creds = self.credentials();
            let mut request = self.client.post(&url).multipart(form).timeout(timeout);
            request = Self::apply_common_headers(request, &creds, self.fingerprint(), None);
            request = Self::apply_custom_headers(request, &creds, true);

            debug!(
                "Multipart request attempt {}/{}: POST {}",
                attempt + 1,
                DEFAULT_RETRY_COUNT,
                redact_url_token(&url)
            );
            match request.send().await {
                Ok(response) => {
                    let status = response.status();
                    if !self.ratelimiter_disabled {
                        self.ratelimit.post_hook(&route_key, response.headers());
                    }
                    if status.is_success() {
                        let text = response.text().await?;
                        return parse_body(&text);
                    }
                    if status == StatusCode::TOO_MANY_REQUESTS {
                        let headers = response.headers();
                        self.wait_out_429(&Method::POST, endpoint, &route_key, headers)
                            .await?;
                        continue;
                    }
                    if status.as_u16() == 401 || status.as_u16() == 403 {
                        self.invalid_requests.record().await?;
                    }
                    let error_body = response.text().await.unwrap_or_default();
                    return Err(status_error(status, &url, error_body));
                }
                // A POST whose outcome is unknown: it may have been posted, so
                // it is never sent again (`ResendPolicy`).
                Err(e) => return Err(e.into()),
            }
        }
        Err(DiscordError::MaxRetriesExceeded)
    }

    /// POST a pre-built multipart form to a path string and deserialize the
    /// response.
    ///
    /// Use this for endpoints like sticker creation that need custom multipart
    /// fields (not the `files[N]` + `payload_json` structure of message
    /// attachments).
    pub async fn post_raw_multipart<T: DeserializeOwned>(
        &self,
        path: String,
        form: reqwest::multipart::Form,
    ) -> Result<T> {
        let url = self.url_for(&path)?;
        let route_key = Ratelimit::get_route_key(&Method::POST, &path);

        // Form is consumed on first use; rebuild is not possible, so we
        // accept a single attempt (multipart bodies cannot be cloned cheaply).
        if !self.ratelimiter_disabled {
            drop(self.ratelimit.global.lock().await);
            self.ratelimit
                .pre_hook(&Method::POST, &path, &route_key)
                .await?;
        }

        let creds = self.credentials();
        let mut request = self
            .client
            .post(&url)
            .multipart(form)
            .timeout(TRANSFER_TIMEOUT);
        request = Self::apply_common_headers(request, &creds, self.fingerprint(), None);
        request = Self::apply_custom_headers(request, &creds, true);
        debug!("Raw multipart POST: {}", redact_url_token(&url));
        let response = request.send().await?;
        let status = response.status();
        if !self.ratelimiter_disabled {
            self.ratelimit.post_hook(&route_key, response.headers());
        }
        if status.is_success() {
            let text = response.text().await?;
            return parse_body(&text);
        }
        if status == StatusCode::TOO_MANY_REQUESTS {
            // The form went with the first attempt, so a 429 is returned.
            let info = self.note_429(&route_key, response.headers()).await?;
            return Err(info.into_error());
        }
        if status.as_u16() == 401 || status.as_u16() == 403 {
            self.invalid_requests.record().await?;
        }
        let error_body = response.text().await.unwrap_or_default();
        Err(status_error(status, &url, error_body))
    }

    /// Make a request and return the response
    async fn request<T: DeserializeOwned, B: Serialize>(
        &self,
        method: Method,
        route: crate::route::Route<'_>,
        body: Option<B>,
    ) -> Result<T> {
        self.request_with_referer(method, route, body, None).await
    }

    /// Make a request with optional referer header
    async fn request_with_referer<T: DeserializeOwned, B: Serialize>(
        &self,
        method: Method,
        route: crate::route::Route<'_>,
        body: Option<B>,
        referer: Option<&str>,
    ) -> Result<T> {
        let response = self
            .do_request_with_referer(method, route, body, referer, None, REQUEST_TIMEOUT)
            .await?;
        let text = response.text().await?;
        parse_body(&text)
    }

    /// Make a request without expecting a response body
    async fn request_no_response<B: Serialize>(
        &self,
        method: Method,
        route: crate::route::Route<'_>,
        body: Option<B>,
    ) -> Result<()> {
        self.do_request_with_referer(method, route, body, None, None, REQUEST_TIMEOUT)
            .await?;
        Ok(())
    }

    /// Make a request that may return either a JSON body or 204 No Content.
    /// Returns `Ok(None)` on 204 (or empty body); otherwise parses the body
    /// as `T` and returns `Ok(Some(_))`.
    pub async fn request_optional<T: DeserializeOwned, B: Serialize>(
        &self,
        method: Method,
        route: crate::route::Route<'_>,
        body: Option<B>,
    ) -> Result<Option<T>> {
        let response = self
            .do_request_with_referer(method, route, body, None, None, REQUEST_TIMEOUT)
            .await?;
        if response.status() == reqwest::StatusCode::NO_CONTENT {
            return Ok(None);
        }
        let text = response.text().await?;
        if text.is_empty() {
            return Ok(None);
        }
        parse_body(&text).map(Some)
    }

    /// PUT variant of [`request_optional`] for the common `add_guild_member`
    /// shape (201 with `Member`, or 204 if already a member).
    pub async fn put_optional<T: DeserializeOwned, B: Serialize>(
        &self,
        route: crate::route::Route<'_>,
        body: B,
    ) -> Result<Option<T>> {
        self.request_optional(Method::PUT, route, Some(body)).await
    }

    /// GET request returning the raw response bytes. Used for binary
    /// endpoints such as guild widget PNGs and CDN downloads. Each attempt
    /// may take 10 minutes, not the 30 s of a JSON request.
    pub async fn get_bytes(&self, route: crate::route::Route<'_>) -> Result<Vec<u8>> {
        let response = self
            .do_request_with_referer(Method::GET, route, None::<()>, None, None, TRANSFER_TIMEOUT)
            .await?;
        let bytes = response.bytes().await?;
        Ok(bytes.to_vec())
    }

    /// Make a request with an `X-Audit-Log-Reason` header.
    ///
    /// Discord audit-log reasons are surfaced in the audit log of the target
    /// guild. The header value must be URL-encoded; this method handles the
    /// encoding so callers pass the raw reason string. Pass `None` to fall
    /// back to the standard request path with no reason header — semantics
    /// are identical to [`request`].
    pub async fn request_with_reason<T: DeserializeOwned, B: Serialize>(
        &self,
        method: Method,
        route: crate::route::Route<'_>,
        body: Option<B>,
        reason: Option<&str>,
    ) -> Result<T> {
        let response = self
            .do_request_with_referer(method, route, body, None, reason, REQUEST_TIMEOUT)
            .await?;
        let text = response.text().await?;
        parse_body(&text)
    }

    /// Variant of [`request_with_reason`] that ignores the response body.
    pub async fn request_with_reason_no_response<B: Serialize>(
        &self,
        method: Method,
        route: crate::route::Route<'_>,
        body: Option<B>,
        reason: Option<&str>,
    ) -> Result<()> {
        self.do_request_with_referer(method, route, body, None, reason, REQUEST_TIMEOUT)
            .await?;
        Ok(())
    }

    /// Compute the value to send in the `Authorization` header.
    ///
    /// Discord accepts three token shapes:
    /// - `Bot <token>` — application bot tokens
    /// - `Bearer <token>` — OAuth2 access tokens
    /// - `<token>` — user / self-bot tokens (bare)
    ///
    /// If the configured token already carries a `Bot `/`Bearer ` prefix we
    /// send it verbatim; otherwise we treat it as a user token and send it
    /// bare. The result is the same (we always send `self.token`) but the
    /// branches make the contract explicit and give us a hook for future
    /// per-flavor behaviour (e.g. dropping super-properties on bot tokens).
    fn auth_header_value(token: &str) -> &str {
        token
    }

    /// The client-fingerprint headers a user token carries, as configured.
    fn fingerprint(&self) -> Fingerprint<'_> {
        Fingerprint {
            super_properties_b64: self.super_properties_b64.as_deref(),
            locale: self.discord_locale.as_deref(),
            timezone: self.discord_timezone.as_deref(),
        }
    }

    /// Apply Discord-specific shared headers (auth, super-properties,
    /// locale, timezone, and optionally the audit-log reason) to a
    /// `RequestBuilder`.
    ///
    /// Header set differs by token flavour:
    ///
    /// - **User / self-bot tokens** carry the Chrome `User-Agent` baked into
    ///   the client builder and the client-fingerprint headers that are set:
    ///   `X-Discord-Locale` (`en-US` unless changed), and `X-Super-Properties`
    ///   and `X-Discord-Timezone` only once set through
    ///   [`Self::set_super_properties_b64`] / [`Self::set_discord_timezone`]
    ///   or `DiscordUserBuilder::super_properties` / `timezone`.
    /// - **Bot / Bearer tokens** suppress every client-fingerprint header
    ///   AND override `User-Agent` to the Discord-mandated
    ///   `DiscordBot (URL, version)` form. Sending Chrome-style headers
    ///   under a bot token routes the request into Discord's Cloudflare WAF
    ///   and returns HTTP 403 with body `{"message":"internal network error","code":40333}`
    ///   — visible to operators as "Missing permission" even when the bot
    ///   has Administrator.
    fn apply_common_headers(
        mut request: reqwest::RequestBuilder,
        creds: &Credentials,
        fingerprint: Fingerprint<'_>,
        reason: Option<&str>,
    ) -> reqwest::RequestBuilder {
        // Authorization. Bot/Bearer tokens are passed through verbatim;
        // user tokens stay bare. Identical wire shape; the predicate below
        // gates the rest of the header set.
        request = request.header(header::AUTHORIZATION, Self::auth_header_value(&creds.token));

        if is_application_token(&creds.token) {
            // Bot path: override User-Agent and skip the fingerprint headers.
            request = request.header(
                header::USER_AGENT,
                concat!(
                    "DiscordBot (https://github.com/lengoclongk59/discord-user-rs, ",
                    env!("CARGO_PKG_VERSION"),
                    ")"
                ),
            );
        } else {
            // User-token path: full client fingerprint.
            if let Some(sp) = fingerprint.super_properties_b64 {
                request = request.header("X-Super-Properties", sp);
            }
            if let Some(loc) = fingerprint.locale {
                request = request.header("X-Discord-Locale", loc);
            }
            if let Some(tz) = fingerprint.timezone {
                request = request.header("X-Discord-Timezone", tz);
            }
        }

        if let Some(raw_reason) = reason {
            // Discord requires the reason be URL-encoded so non-ASCII and
            // header-illegal characters survive the wire.
            let encoded = urlencoding::encode(raw_reason).into_owned();
            request = request.header("X-Audit-Log-Reason", encoded);
        }
        request
    }

    /// Internal request method with retry logic and optional referer.
    /// `timeout` covers one attempt, from connecting until the body is read.
    async fn do_request_with_referer<B: Serialize>(
        &self,
        method: Method,
        route: crate::route::Route<'_>,
        body: Option<B>,
        referer: Option<&str>,
        reason: Option<&str>,
        timeout: Duration,
    ) -> Result<Response> {
        let path_cow = route.path();
        let endpoint = path_cow.as_ref();
        let url = self.url_for(endpoint)?;
        let route_key = Ratelimit::get_route_key(&method, endpoint);
        // An attempt got a 5xx or no answer, so Discord may have carried it
        // out before this one.
        let mut sent_before = false;

        for attempt in 0..DEFAULT_RETRY_COUNT {
            if !self.ratelimiter_disabled {
                // Wait for any active global rate limits to expire
                drop(self.ratelimit.global.lock().await);

                self.ratelimit
                    .pre_hook(&method, endpoint, &route_key)
                    .await?;
            }

            let creds = self.credentials();
            let mut request = self.client.request(method.clone(), &url).timeout(timeout);

            // Add authorization, super-properties, locale, timezone, and
            // optional audit-log reason headers.
            request = Self::apply_common_headers(request, &creds, self.fingerprint(), reason);

            // Add referer header if provided
            if let Some(ref_url) = referer {
                request = request.header(header::REFERER, ref_url);
            }

            // Add custom headers
            request = Self::apply_custom_headers(request, &creds, false);

            // Add body if present
            if let Some(ref b) = body {
                request = request.json(b);
            }

            debug!(
                "Request attempt {}/{}: {} {}",
                attempt + 1,
                DEFAULT_RETRY_COUNT,
                method,
                redact_url_token(&url)
            );

            let result = request.send().await;

            match result {
                Ok(response) => {
                    let status = response.status();
                    if !self.ratelimiter_disabled {
                        self.ratelimit.post_hook(&route_key, response.headers());
                    }

                    if status.is_success() {
                        return Ok(response);
                    }

                    if status == StatusCode::TOO_MANY_REQUESTS {
                        self.wait_out_429(&method, endpoint, &route_key, response.headers())
                            .await?;
                        continue;
                    }

                    // Cloudflare 1015 budget: track 401 / 403 alongside 429
                    // so callers can throttle voluntarily before the ban hits.
                    if status.as_u16() == 401 || status.as_u16() == 403 {
                        self.invalid_requests.record().await?;
                    }

                    // Parse error response body; if reading fails, surface the read error directly
                    let error_body = match response.text().await {
                        Ok(text) => text,
                        Err(e) => {
                            return Err(e.into());
                        }
                    };

                    // Diagnostic: log every non-success, non-rate-limit Discord response
                    // so we can see exactly what the API replied with when classification
                    // happens.
                    warn!(
                        discord.status = status.as_u16(),
                        discord.method = %method,
                        discord.url = %redact_url_token(&url),
                        discord.body_len = error_body.len(),
                        discord.body = %error_body.chars().take(500).collect::<String>(),
                        "Discord API non-success response"
                    );

                    // Retry on server errors, when the outcome may be repeated
                    if status.is_server_error()
                        && attempt < DEFAULT_RETRY_COUNT - 1
                        && self.resend.resends_after_unknown_outcome(&method)
                    {
                        sent_before = true;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }

                    let error = status_error(status, &url, error_body);
                    if sent_before
                        && method == Method::DELETE
                        && matches!(error, DiscordError::NotFound { .. })
                    {
                        return Err(DiscordError::Context {
                            context: "DELETE answered 404 when sent again: an earlier attempt \
                                      got a 5xx or no answer and may have carried it out"
                                .to_string(),
                            source: Box::new(error),
                        });
                    }
                    return Err(error);
                }
                Err(e) => {
                    // Converted first: the raw error's Display holds the URL.
                    let e = DiscordError::from(e);
                    error!(error = %e, "Request error");
                    if attempt < DEFAULT_RETRY_COUNT - 1
                        && self.resend.resends_after_unknown_outcome(&method)
                    {
                        sent_before = true;
                        tokio::time::sleep(Duration::from_secs(2)).await;
                        continue;
                    }
                    return Err(e);
                }
            }
        }

        Err(DiscordError::MaxRetriesExceeded)
    }

    /// Count a 429 toward the Cloudflare budget and record its bucket, so
    /// the next `pre_hook` honours the new reset rather than re-spamming it.
    async fn note_429(
        &self,
        route_key: &str,
        headers: &header::HeaderMap,
    ) -> Result<RateLimitInfo> {
        let info = Self::extract_rate_limit_info(headers);
        // Cloudflare 1015 budget: 401 / 403 / 429 each count toward the
        // 10k/10min ban window, except a 429 on a shared (per-resource)
        // limit, which Discord does not count.
        if info.scope.as_deref() != Some("shared") {
            self.invalid_requests.record().await?;
        }
        if !self.ratelimiter_disabled {
            self.ratelimit
                .record_429(route_key, headers, info.retry_after);
        }
        Ok(info)
    }

    /// Handle a 429 for a request that can be sent again: wait it out
    /// (`Ok`, send again), holding every route while a global limit lasts.
    /// With the rate limiter disabled, under [`ResendPolicy::Never`], or for
    /// a wait over `MAX_RETRY_AFTER_SECONDS`, return it as
    /// [`DiscordError::RateLimited`] instead.
    async fn wait_out_429(
        &self,
        method: &Method,
        endpoint: &str,
        route_key: &str,
        headers: &header::HeaderMap,
    ) -> Result<()> {
        let info = self.note_429(route_key, headers).await?;
        if self.ratelimiter_disabled
            || !self.resend.resends_after_rate_limit()
            || info.retry_after > MAX_RETRY_AFTER_SECONDS as f64
        {
            return Err(info.into_error());
        }

        // At least 2 s, so a 0 or a missing header does not spin.
        let wait = Duration::from_secs_f64(info.retry_after.max(2.0));
        debug!(
            "Rate limited (global: {}), waiting {:.2} seconds",
            info.global,
            wait.as_secs_f64()
        );

        // Held while sleeping: no other route proceeds during a global limit.
        let _global_guard = if info.global {
            Some(self.ratelimit.global.lock().await)
        } else {
            None
        };

        if let Some(cb) = &self.ratelimit.callback {
            let limit = headers
                .get("x-ratelimit-limit")
                .and_then(|h| h.to_str().ok())
                .and_then(|s| s.parse::<u64>().ok())
                .unwrap_or(0);

            cb(RatelimitInfo {
                timeout: wait,
                limit,
                method: method.clone(),
                path: redact_url_token(endpoint),
                global: info.global,
            });
        }

        tokio::time::sleep(wait).await;
        Ok(())
    }

    /// Extract rate limit info from headers. A missing or non-finite
    /// `Retry-After` reads as 5 s.
    fn extract_rate_limit_info(headers: &header::HeaderMap) -> RateLimitInfo {
        let retry_after = header_secs(headers, "retry-after").unwrap_or(5.0);

        let bucket = headers
            .get("x-ratelimit-bucket")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string());

        let global = headers
            .get("x-ratelimit-global")
            .and_then(|h| h.to_str().ok())
            .map(|s| s == "true")
            .unwrap_or(false);

        let scope = headers
            .get("x-ratelimit-scope")
            .and_then(|h| h.to_str().ok())
            .map(|s| s.to_string());

        RateLimitInfo {
            retry_after,
            bucket,
            global,
            scope,
        }
    }
}

/// The client-fingerprint headers a user-token request carries.
#[derive(Clone, Copy)]
struct Fingerprint<'a> {
    super_properties_b64: Option<&'a str>,
    locale: Option<&'a str>,
    timezone: Option<&'a str>,
}

/// A bot (`Bot `) or OAuth2 (`Bearer `) token, as opposed to a user token.
fn is_application_token(token: &str) -> bool {
    let t = token.trim_start();
    t.starts_with("Bot ") || t.starts_with("Bearer ")
}

#[cfg(test)]
mod tests {
    use reqwest::header::{HeaderMap, HeaderValue};

    use super::*;

    #[test]
    fn test_extract_rate_limit_info() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("12.5"));
        headers.insert(
            "x-ratelimit-bucket",
            HeaderValue::from_static("test-bucket"),
        );
        headers.insert("x-ratelimit-global", HeaderValue::from_static("true"));
        headers.insert("x-ratelimit-scope", HeaderValue::from_static("shared"));

        let info = DiscordHttpClient::extract_rate_limit_info(&headers);

        assert_eq!(info.retry_after, 12.5);
        assert_eq!(info.bucket.unwrap(), "test-bucket");
        assert!(info.global);
        assert_eq!(info.scope.unwrap(), "shared");
    }

    #[test]
    fn test_extract_rate_limit_info_defaults() {
        let headers = HeaderMap::new();
        let info = DiscordHttpClient::extract_rate_limit_info(&headers);

        assert_eq!(info.retry_after, 5.0);
        assert!(info.bucket.is_none());
        assert!(!info.global);
        assert!(info.scope.is_none());
    }

    #[tokio::test]
    async fn invalid_request_tracker_counts_and_prunes() {
        let tracker = InvalidRequestTracker::default();
        assert_eq!(tracker.count().await, 0);
        let n1 = tracker.record().await.unwrap();
        let n2 = tracker.record().await.unwrap();
        assert_eq!(n1, 1);
        assert_eq!(n2, 2);
        assert_eq!(tracker.count().await, 2);
    }

    #[test]
    fn the_default_policy_resends_only_what_cannot_be_carried_out_twice() {
        let policy = ResendPolicy::default();
        assert_eq!(policy, ResendPolicy::IdempotentOnly);
        assert!(policy.resends_after_rate_limit());
        for method in [
            Method::GET,
            Method::HEAD,
            Method::OPTIONS,
            Method::PUT,
            Method::DELETE,
        ] {
            assert!(policy.resends_after_unknown_outcome(&method), "{method}");
        }
        for method in [Method::POST, Method::PATCH] {
            assert!(!policy.resends_after_unknown_outcome(&method), "{method}");
        }
    }

    #[test]
    fn the_never_policy_resends_nothing() {
        let policy = ResendPolicy::Never;
        assert!(!policy.resends_after_rate_limit());
        for method in [
            Method::GET,
            Method::PUT,
            Method::DELETE,
            Method::POST,
            Method::PATCH,
        ] {
            assert!(!policy.resends_after_unknown_outcome(&method), "{method}");
        }
    }

    #[test]
    fn an_empty_body_reads_as_null() {
        parse_body::<()>("").unwrap();
        parse_body::<()>("  ").unwrap();
        assert_eq!(parse_body::<Option<u8>>("").unwrap(), None);
        assert_eq!(parse_body::<u8>("7").unwrap(), 7);
        assert!(parse_body::<u8>("").is_err());
    }

    #[test]
    fn a_replaced_credential_reaches_every_clone() {
        let client = DiscordHttpClient::new("first", None, false);
        let clone = client.clone();
        client.set_token("second");
        assert_eq!(clone.token(), "second");

        let headers = HashMap::from([
            ("Authorization".to_string(), "third".to_string()),
            ("cookie".to_string(), "a=b".to_string()),
        ]);
        assert!(clone.replace_headers(headers));
        assert_eq!(client.token(), "third");
        assert_eq!(
            client
                .credentials()
                .headers
                .get("cookie")
                .map(String::as_str),
            Some("a=b")
        );

        assert!(!client.replace_headers(HashMap::from([("cookie".to_string(), "c=d".to_string())])));
        assert_eq!(
            client.token(),
            "third",
            "a refused replacement changes nothing"
        );
    }

    #[test]
    fn a_relative_route_goes_to_the_configured_base() {
        let client =
            DiscordHttpClient::new("t", None, false).with_api_base("http://127.0.0.1:9/api/v10/");
        assert_eq!(
            client.url_for("channels/1/messages").unwrap(),
            "http://127.0.0.1:9/api/v10/channels/1/messages"
        );
        assert_eq!(
            client
                .url_for("https://discord.com/api/v9/interactions")
                .unwrap(),
            "https://discord.com/api/v9/interactions"
        );
        assert_eq!(
            DiscordHttpClient::new("t", None, false)
                .url_for("/users/@me")
                .unwrap(),
            format!("{API_BASE}/users/@me")
        );
    }

    #[test]
    fn a_dot_segment_in_a_route_path_is_refused() {
        let traversals = [
            "webhooks/1/x/../../channels/2/messages",
            "webhooks/1/..",
            "webhooks/1/./x",
            "webhooks/1/%2e%2E/channels/2/messages",
            "webhooks/1/.%2e/x",
            "webhooks/1/x\\..\\..\\channels/2/messages",
            "webhooks/1/.\t./x",
            "webhooks/1/.\n.",
            "webhooks/1/.. ",
            "invites/..?with_counts=true",
            "invites/..#x",
        ];
        for endpoint in traversals {
            let naive = format!("api/v10/{endpoint}");
            let parsed = url::Url::parse(&format!("https://discord.com/{naive}")).unwrap();
            assert!(
                parsed.path()[1..].split('/').count() < naive.split('/').count(),
                "the URL parser should resolve a dot segment in {endpoint:?}, got {}",
                parsed.path()
            );
            assert!(
                has_dot_segment(endpoint),
                "{endpoint:?} resolves a dot segment and must be refused"
            );
        }
        // The documented attack: a webhook token that escapes to a user route.
        let escalation = "webhooks/1/x/../../../channels/2/messages";
        assert_eq!(
            url::Url::parse(&format!("https://discord.com/api/v10/{escalation}"))
                .unwrap()
                .path(),
            "/api/v10/channels/2/messages"
        );
        let client = DiscordHttpClient::new("t", None, false);
        assert!(matches!(
            client.url_for(escalation),
            Err(DiscordError::InvalidRequest(_))
        ));
    }

    #[test]
    fn ordinary_route_paths_pass_the_dot_segment_check() {
        let paths = [
            "channels/1/messages?before=2&limit=50",
            "webhooks/1/tok-en_123/slack?wait=true",
            "webhooks/1/tok/messages/@original",
            "channels/1/messages/2/reactions/%F0%9F%91%8D/@me",
            "channels/1/messages/2/reactions/name%3A3/@me",
            "guilds/1/messages/search?content=a/../b",
            "users/@me/settings-proto/1",
            "invites/discord-developers",
            "https://discord.com/api/v9/interactions",
            "webhooks/1/a..b/x.y",
        ];
        for endpoint in paths {
            assert!(
                !has_dot_segment(endpoint),
                "{endpoint:?} has no dot segment and must be allowed"
            );
        }
    }

    #[test]
    fn a_route_key_holds_a_hash_of_its_token_not_the_token() {
        let key = |endpoint| Ratelimit::get_route_key(&Method::POST, endpoint);
        for endpoint in [
            "webhooks/1/SECRET?wait=true",
            "webhooks/1/SECRET/messages/2",
            "interactions/3/SECRET/callback",
        ] {
            let key = key(endpoint);
            assert!(
                !key.contains("SECRET"),
                "the bucket key holds the token: {key}"
            );
            let logged = redact_url_token(&key);
            assert!(!logged.contains("SECRET"), "{key} is logged as {logged}");
        }
        assert_ne!(
            key("webhooks/1/A/messages/@original"),
            key("webhooks/1/B/messages/@original"),
            "two interactions' follow-ups share the application's webhook id but not a bucket"
        );
        assert_eq!(key("webhooks/1/A?wait=true"), key("webhooks/1/A"));
        assert_eq!(key("channels/1/messages"), "POST/channels/1/messages");
    }

    #[test]
    fn record_429_seeds_bucket_with_reset() {
        let rl = Ratelimit::default();
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-limit", HeaderValue::from_static("5"));
        headers.insert("x-ratelimit-reset-after", HeaderValue::from_static("3.5"));
        rl.record_429("GET /test", &headers, 1.0);
        let bucket = rl.buckets.get("GET /test").unwrap();
        assert_eq!(bucket.remaining, 0);
        assert_eq!(bucket.limit, 5);
        let left = bucket.reset_at - Instant::now();
        assert!(
            left > Duration::from_secs(3) && left <= Duration::from_millis(3500),
            "{left:?}"
        );
    }

    /// Rate-limit headers as Discord sends them on a bucket left at zero.
    fn exhausted(reset_after: &'static str, reset: &'static str) -> HeaderMap {
        let mut headers = HeaderMap::new();
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("0"));
        headers.insert("x-ratelimit-limit", HeaderValue::from_static("1"));
        headers.insert(
            "x-ratelimit-reset-after",
            HeaderValue::from_static(reset_after),
        );
        headers.insert("x-ratelimit-reset", HeaderValue::from_static(reset));
        headers
    }

    #[test]
    fn reset_after_wins_over_an_epoch_reset_from_another_clock() {
        let rl = Ratelimit::default();
        // An epoch far in the future, as a local clock running slow would see it.
        rl.post_hook("k", &exhausted("2", "99999999999"));
        let left = rl.buckets.get("k").unwrap().reset_at - Instant::now();
        assert!(left <= Duration::from_secs(2), "{left:?}");

        let mut epoch_only = exhausted("0", "0");
        epoch_only.remove("x-ratelimit-reset-after");
        rl.post_hook("k", &epoch_only);
        assert!(
            rl.buckets.get("k").unwrap().reset_at <= Instant::now(),
            "without Reset-After the epoch is read against the local clock"
        );
    }

    #[tokio::test]
    async fn non_finite_or_huge_rate_limit_headers_do_not_panic() {
        for value in ["NaN", "inf", "-inf", "1e300"] {
            let header = HeaderValue::from_static(value);
            let mut headers = HeaderMap::new();
            headers.insert("retry-after", header.clone());
            let info = DiscordHttpClient::extract_rate_limit_info(&headers);
            assert!(
                info.retry_after.is_finite(),
                "{value}: {}",
                info.retry_after
            );

            let rl = Ratelimit::default();
            rl.post_hook("k", &exhausted(value, value));
            let fallback: f64 = value.parse().unwrap();
            rl.record_429("k", &exhausted(value, value), fallback);
            let waited =
                tokio::time::timeout(Duration::from_secs(1), rl.pre_hook(&Method::GET, "k", "k"))
                    .await
                    .unwrap_or_else(|_| panic!("{value}: pre_hook hung"));
            assert!(waited.is_ok(), "{value}: {waited:?}");
        }
    }

    #[tokio::test]
    async fn a_bucket_reset_over_30_s_away_is_returned_not_slept_through() {
        let rl = Ratelimit::default();
        rl.post_hook("k", &exhausted("600", "0"));
        let result = tokio::time::timeout(
            Duration::from_secs(1),
            rl.pre_hook(&Method::PATCH, "channels/1", "k"),
        )
        .await
        .expect("pre_hook returns at once");
        match result {
            Err(DiscordError::RateLimited { retry_after, .. }) => {
                assert!(retry_after > 590.0 && retry_after <= 600.0, "{retry_after}")
            }
            other => panic!("expected RateLimited, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn concurrent_requests_take_the_slots_the_last_answer_left() {
        let rl = Ratelimit::default();
        let mut headers = exhausted("20", "0");
        headers.insert("x-ratelimit-remaining", HeaderValue::from_static("2"));
        headers.insert("x-ratelimit-limit", HeaderValue::from_static("5"));
        rl.post_hook("k", &headers);
        for _ in 0..2 {
            tokio::time::timeout(
                Duration::from_millis(100),
                rl.pre_hook(&Method::POST, "channels/1/messages", "k"),
            )
            .await
            .expect("a slot is left, so the request goes at once")
            .unwrap();
        }
        assert!(
            tokio::time::timeout(
                Duration::from_millis(100),
                rl.pre_hook(&Method::POST, "channels/1/messages", "k"),
            )
            .await
            .is_err(),
            "the third request waits for the reset although no answer said 0"
        );
    }

    #[tokio::test]
    async fn a_shared_scope_429_is_not_counted_toward_the_invalid_request_budget() {
        let client = DiscordHttpClient::new("t", None, false);
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("1"));
        headers.insert("x-ratelimit-scope", HeaderValue::from_static("shared"));
        client.note_429("k", &headers).await.unwrap();
        assert_eq!(client.invalid_request_count().await, 0);

        headers.insert("x-ratelimit-scope", HeaderValue::from_static("user"));
        client.note_429("k", &headers).await.unwrap();
        assert_eq!(client.invalid_request_count().await, 1);
    }

    #[test]
    fn buckets_whose_reset_passed_are_dropped_when_another_is_stored() {
        let rl = Ratelimit::default();
        let bucket = |reset_at| RatelimitingBucket {
            remaining: 0,
            limit: 1,
            reset_at,
        };
        rl.buckets.insert("old".to_string(), bucket(Instant::now()));
        rl.buckets.insert(
            "live".to_string(),
            bucket(Instant::now() + Duration::from_secs(60)),
        );
        rl.post_hook("new", &exhausted("1", "0"));
        assert!(rl.buckets.get("old").is_none());
        assert!(rl.buckets.get("live").is_some());
        assert!(rl.buckets.get("new").is_some());
    }

    #[test]
    fn a_404_names_the_resource_discord_names() {
        let case = |url: &str, body: &str| match not_found(url, body) {
            DiscordError::NotFound {
                resource_type,
                id,
                code,
                message,
            } => (resource_type, id, code, message),
            other => panic!("{other:?}"),
        };
        assert_eq!(
            case(
                "https://discord.com/api/v10/channels/1/messages/2",
                r#"{"message":"Unknown Message","code":10008}"#
            ),
            (
                "message".into(),
                "2".into(),
                Some(10008),
                "Unknown Message".into()
            )
        );
        assert_eq!(
            case(
                "https://discord.com/api/v10/channels/1/messages/2",
                r#"{"message":"Unknown Channel","code":10003}"#
            ),
            (
                "channel".into(),
                "1".into(),
                Some(10003),
                "Unknown Channel".into()
            )
        );
        assert_eq!(
            case(
                "guilds/1/members/2/roles/3?x=4",
                r#"{"message":"Unknown Role","code":10011}"#
            ),
            (
                "role".into(),
                "3".into(),
                Some(10011),
                "Unknown Role".into()
            )
        );
        assert_eq!(
            case(
                "https://discord.com/api/v10/webhooks/1/SECRET",
                r#"{"code":10015}"#
            )
            .1,
            "1",
            "the id is the webhook's, never its token"
        );
        assert_eq!(
            case("https://discord.com/api/v10/nowhere", ""),
            (
                "resource".into(),
                "unknown".into(),
                None,
                "Not Found".into()
            )
        );
    }
}
