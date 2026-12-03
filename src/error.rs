//! Error types for the `discord-user-rs` library

use thiserror::Error;

/// Result type alias for discord operations
pub type Result<T> = std::result::Result<T, DiscordError>;

/// `url`, a full URL or a route path, with the token after `webhooks/{id}/`
/// or `interactions/{id}/` replaced by `:token`.
///
/// Webhook and interaction tokens are credentials that sit in the URL path
/// (`ExecuteWebhook`, the `*WithToken` routes, interaction callbacks and
/// follow-ups): anyone holding one can post as the webhook. A URL or route
/// key goes through this before it is logged or kept in an error.
pub(crate) fn redact_url_token(url: &str) -> String {
    let segments: Vec<&str> = url.split('/').collect();
    let mut redacted: Vec<String> = Vec::with_capacity(segments.len());
    for (i, segment) in segments.iter().enumerate() {
        let is_token =
            i >= 2 && matches!(segments[i - 2], "webhooks" | "interactions") && !segment.is_empty();
        if is_token {
            // Keep a query or fragment that rides on the token segment.
            let tail = segment.find(['?', '#']).map_or("", |at| &segment[at..]);
            redacted.push(format!(":token{tail}"));
        } else {
            redacted.push((*segment).to_string());
        }
    }
    redacted.join("/")
}

/// Errors that can occur during Discord operations
#[derive(Error, Debug)]
pub enum DiscordError {
    /// WebSocket connection error
    #[error("WebSocket error: {0}")]
    WebSocket(Box<tokio_tungstenite::tungstenite::Error>),

    /// HTTP request error.
    ///
    /// Built through `From<reqwest::Error>`, which replaces a webhook or
    /// interaction token in the error's URL with `:token`, so `Display`,
    /// `Debug` and the `source()` chain cannot show it. A value built
    /// directly keeps whatever URL its error has.
    #[error("HTTP error: {0}")]
    Http(#[source] reqwest::Error),

    /// JSON serialization/deserialization error
    #[error("JSON error: {0}")]
    Json(#[from] serde_json::Error),

    /// Rate limited by Discord
    #[error("Rate limited, retry after {retry_after}s (global: {global}, bucket: {bucket:?}, scope: {scope:?})")]
    RateLimited {
        retry_after: f64,
        bucket: Option<String>,
        global: bool,
        scope: Option<String>,
    },

    /// Account verification required
    #[error("Account verification required")]
    VerificationRequired,

    /// Captcha required
    #[error("Captcha required: {service}")]
    CaptchaRequired { service: String },

    /// Gateway connection failed
    #[error("Gateway connection failed: {0}")]
    GatewayConnection(String),

    /// Authentication failed
    #[error("Authentication failed")]
    AuthenticationFailed,

    /// WebSocket not initialized
    #[error("WebSocket not initialized, call init() first")]
    NotInitialized,

    /// Request timeout
    #[error("Request timed out")]
    Timeout,

    /// Invalid or expired token
    #[error("Invalid token")]
    InvalidToken,

    /// Discord answered 404.
    ///
    /// `resource_type` is the resource Discord's JSON error `code` names
    /// (10008 "Unknown Message" is `message`) and `id` the route segment
    /// after that resource's collection. For a code the client does not
    /// know they are `resource` and `unknown`; `code` and `message` say
    /// what Discord did not find.
    #[error("{message} ({resource_type} {id})")]
    NotFound {
        resource_type: String,
        id: String,
        /// Discord's JSON error code, when the body had one.
        code: Option<u64>,
        /// Discord's error message, or `Not Found` without one.
        message: String,
    },

    /// Discord answered 403. `permission` is Discord's error message.
    #[error("Missing permission: {permission}")]
    PermissionDenied {
        permission: String,
        /// Discord's JSON error code (50001 Missing Access, 50013 Missing
        /// Permissions, ...), when the body had one.
        code: Option<u64>,
    },

    /// Invalid request parameters
    #[error("Invalid request: {0}")]
    InvalidRequest(String),

    /// Maximum retries exceeded
    #[error("Maximum retries exceeded")]
    MaxRetriesExceeded,

    /// Cloudflare invalid-request budget threshold reached.
    ///
    /// Discord's CDN tracks invalid responses (HTTP 401/403/429) per IP and
    /// applies a temporary IP ban (Cloudflare error 1015) when the count
    /// exceeds 10,000 within a rolling 10-minute window. Callers that opt in
    /// to fail-fast behaviour can observe this variant before the ban hits.
    #[error("invalid-request budget threshold reached: {count} invalid responses in the last 10 minutes (Cloudflare 1015 risk)")]
    InvalidRequestThresholdReached { count: usize },

    /// Gateway requested a reconnection (opcode 7)
    #[error("Gateway requested reconnection")]
    GatewayReconnectRequested,

    /// An HTTP response with a non-2xx status that doesn't map to a more
    /// specific variant.  Preserves the raw status code and response body for
    /// inspection by callers.
    #[error("HTTP {status}: {body}")]
    UnexpectedStatusCode { status: u16, body: String },

    /// Discord's API returned a 5xx status indicating a server-side error.
    #[error("Discord service error ({status}): {body}")]
    ServiceError { status: u16, body: String },

    /// Model-level validation error — caught before any HTTP request is made.
    ///
    /// Returned by request structs / operation methods when the provided data
    /// violates a known Discord constraint (e.g. message too long, too many
    /// embeds).  No network request is ever sent when this variant is returned.
    #[error("Model validation error: {0}")]
    Model(ModelError),

    /// Generic error (use specific variants when possible)
    #[error("{0}")]
    Other(String),

    /// Error with context
    #[error("{context}")]
    Context {
        context: String,
        #[source]
        source: Box<DiscordError>,
    },
}

/// Specific model-level constraint violations.
///
/// Each variant maps to a Discord API constraint that can be checked locally
/// without making a network request.
#[derive(Error, Debug, Clone, PartialEq)]
pub enum ModelError {
    /// Message content exceeds the 2000-character limit.
    #[error("message content is too long: {0} characters (max 2000)")]
    MessageTooLong(usize),

    /// More than 10 embeds were supplied in a single message.
    #[error("too many embeds: {0} (max 10)")]
    EmbedAmount(usize),

    /// An embed's total character count exceeds 6000.
    #[error("embed is too large: {0} characters (max 6000)")]
    EmbedTooLarge(usize),

    /// More than 3 stickers were attached to a single message.
    #[error("too many stickers: {0} (max 3)")]
    StickerAmount(usize),

    /// Bulk-delete requires between 2 and 100 message IDs.
    #[error("invalid bulk-delete count: {0} (must be 2-100)")]
    BulkDeleteAmount(usize),

    /// A name is shorter than the minimum allowed length.
    #[error("name too short: {0} characters (min {1})")]
    NameTooShort(usize, usize),

    /// A name exceeds the maximum allowed length.
    #[error("name too long: {0} characters (max {1})")]
    NameTooLong(usize, usize),

    /// The member lacks a required permission.
    #[error("invalid permissions: required {required:#b}, present {present:#b}")]
    InvalidPermissions { required: u64, present: u64 },

    /// A role or channel hierarchy constraint was violated.
    #[error("hierarchy constraint violated")]
    Hierarchy,

    /// Cannot send messages to a bot account.
    #[error("cannot send messages to a bot")]
    MessagingBot,

    /// The channel type is incompatible with the requested operation.
    #[error("invalid channel type for this operation")]
    InvalidChannelType,

    /// Guild name must be 2-100 characters.
    #[error("guild name must be 2-100 characters (got {0})")]
    GuildNameLength(usize),

    /// Channel topic must be 0-1024 characters.
    #[error("channel topic must be 0-1024 characters (got {0})")]
    ChannelTopicLength(usize),

    /// Role name must be 1-100 characters.
    #[error("role name must be 1-100 characters (got {0})")]
    RoleNameLength(usize),

    /// Webhook name must be 1-80 characters.
    #[error("webhook name must be 1-80 characters (got {0})")]
    WebhookNameLength(usize),

    /// Invite max_age must be 0-604800 seconds.
    #[error("invite max_age must be 0-604800 seconds (got {0})")]
    InviteMaxAge(u32),

    /// Invite max_uses must be 0-100.
    #[error("invite max_uses must be 0-100 (got {0})")]
    InviteMaxUses(u32),
}

impl From<tokio_tungstenite::tungstenite::Error> for DiscordError {
    fn from(err: tokio_tungstenite::tungstenite::Error) -> Self {
        DiscordError::WebSocket(Box::new(err))
    }
}

impl From<ModelError> for DiscordError {
    fn from(e: ModelError) -> Self {
        DiscordError::Model(e)
    }
}

impl From<reqwest::Error> for DiscordError {
    fn from(error: reqwest::Error) -> Self {
        let redacted = error.url().map(|url| redact_url_token(url.as_str()));
        let error = match redacted.map(|url| reqwest::Url::parse(&url)) {
            Some(Ok(url)) => error.with_url(url),
            Some(Err(_)) => error.without_url(),
            None => error,
        };
        DiscordError::Http(error)
    }
}

impl DiscordError {
    /// Whether sending the request again is safe whatever its method,
    /// because Discord carried nothing out: a rate limit, a connection that
    /// never opened, or a gateway connection failure.
    ///
    /// A 5xx or a timeout is not retryable: Discord may already have carried
    /// the request out, and a POST sent again posts twice. See
    /// [`Self::is_outcome_unknown`].
    pub fn is_retryable(&self) -> bool {
        match self {
            // Rate limits are temporary
            Self::RateLimited { .. } => true,

            // Gateway requested reconnection
            Self::GatewayReconnectRequested => true,

            // Connection failures are usually retryable
            Self::GatewayConnection(_) => true,
            Self::WebSocket(_) => true,

            // A connect failure sent nothing; a 429 carried nothing out.
            Self::Http(e) => {
                e.is_connect() || e.status() == Some(reqwest::StatusCode::TOO_MANY_REQUESTS)
            }

            // Recursively check source for Context errors
            Self::Context { source, .. } => source.is_retryable(),

            // Auth errors, invalid data, permissions, unknown outcomes, etc.
            // are not retryable
            Self::Timeout
            | Self::ServiceError { .. }
            | Self::VerificationRequired
            | Self::CaptchaRequired { .. }
            | Self::AuthenticationFailed
            | Self::NotInitialized
            | Self::InvalidToken
            | Self::NotFound { .. }
            | Self::PermissionDenied { .. }
            | Self::InvalidRequest(_)
            | Self::MaxRetriesExceeded
            | Self::Json(_)
            | Self::Other(_)
            | Self::Model(_)
            | Self::UnexpectedStatusCode { .. }
            | Self::InvalidRequestThresholdReached { .. } => false,
        }
    }

    /// Whether Discord may or may not have carried the request out: a 5xx,
    /// a timeout, or a connection lost after the request went out.
    ///
    /// Sending it again is safe only for an idempotent method (GET, HEAD,
    /// OPTIONS, PUT, DELETE), which is what
    /// [`ResendPolicy::IdempotentOnly`](crate::client::ResendPolicy::IdempotentOnly)
    /// does. A POST or a PATCH sent again may be carried out twice.
    pub fn is_outcome_unknown(&self) -> bool {
        match self {
            Self::ServiceError { .. } | Self::Timeout => true,
            Self::Http(e) => {
                !e.is_connect()
                    && (e.is_timeout()
                        || e.is_request()
                        || e.status().is_some_and(|status| status.is_server_error()))
            }
            Self::Context { source, .. } => source.is_outcome_unknown(),
            _ => false,
        }
    }
}

/// Trait for adding context to results
pub trait WithContext<T> {
    fn context<C>(self, context: C) -> Result<T>
    where
        C: std::fmt::Display + Send + Sync + 'static;

    fn with_context<C, F>(self, f: F) -> Result<T>
    where
        C: std::fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C;
}

impl<T, E> WithContext<T> for std::result::Result<T, E>
where
    E: Into<DiscordError>,
{
    fn context<C>(self, context: C) -> Result<T>
    where
        C: std::fmt::Display + Send + Sync + 'static,
    {
        self.map_err(|e| DiscordError::Context {
            context: context.to_string(),
            source: Box::new(e.into()),
        })
    }

    fn with_context<C, F>(self, f: F) -> Result<T>
    where
        C: std::fmt::Display + Send + Sync + 'static,
        F: FnOnce() -> C,
    {
        self.map_err(|e| DiscordError::Context {
            context: f().to_string(),
            source: Box::new(e.into()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn webhook_and_interaction_tokens_are_redacted() {
        let cases = [
            (
                "https://discord.com/api/v10/webhooks/1/SECRET",
                "https://discord.com/api/v10/webhooks/1/:token",
            ),
            (
                "webhooks/1/SECRET/messages/@original",
                "webhooks/1/:token/messages/@original",
            ),
            (
                "webhooks/1/SECRET/slack?wait=true",
                "webhooks/1/:token/slack?wait=true",
            ),
            ("webhooks/1/SECRET?wait=true", "webhooks/1/:token?wait=true"),
            (
                "interactions/2/SECRET/callback",
                "interactions/2/:token/callback",
            ),
            ("POST/webhooks/1/SECRET", "POST/webhooks/1/:token"),
        ];
        for (url, want) in cases {
            assert_eq!(redact_url_token(url), want, "redacting {url:?}");
        }
    }

    #[test]
    fn urls_without_a_token_are_unchanged() {
        for url in [
            "https://discord.com/api/v10/webhooks/1",
            "guilds/1/webhooks",
            "channels/1/webhooks",
            "channels/1/messages?limit=50",
            "users/@me",
        ] {
            assert_eq!(redact_url_token(url), url);
        }
    }
}
