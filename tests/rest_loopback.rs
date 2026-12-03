//! Drives `DiscordHttpClient` against a scripted HTTP server on 127.0.0.1.
//!
//! Every test here talks to a local listener only: the client is pointed at it
//! with `with_api_base`. The server records each request it receives and
//! answers from a script, so a test can count how many times one call was
//! sent, which is the whole question for the resend policy: a re-sent POST
//! is a second message.

use std::{
    cell::RefCell,
    collections::HashMap,
    sync::{Arc, Mutex, Once},
    time::{Duration, Instant},
};

use discord_user::{
    client::{DiscordHttpClient, ResendPolicy},
    events::EventEmitter,
    gateway::Gateway,
    operations::{
        GuildOps, LobbyOps, MessageOps, ScheduledEventOps, SoundboardOps, StatusOps, ThreadOps,
    },
    proto::{CustomStatus, PreloadedUserSettings, StatusSettings},
    route::Route,
    BulkUpdateLobbyMembersRequest, ChannelId, CreateAttachment, DiscordContext, DiscordError,
    DiscordUserBuilder, GuildId, MessageId, ScheduledEventId, UserId, UserStatus,
};
use serde_json::{json, Value};
use tokio::{
    io::{AsyncReadExt, AsyncWriteExt},
    net::{TcpListener, TcpStream},
    time::timeout,
};

/// What the server does with one request.
#[derive(Clone)]
enum Reply {
    /// Answer with this status, these extra headers and this body.
    Status(u16, Vec<(&'static str, &'static str)>, &'static str),
    /// Read the request, then close the connection without answering: the
    /// client cannot know whether the request was carried out.
    Hangup,
}

/// One request as the server received it.
#[derive(Debug, Clone)]
struct Seen {
    method: String,
    path: String,
    /// Lower-cased names, in arrival order, repeats kept.
    headers: Vec<(String, String)>,
    body: String,
}

impl Seen {
    fn header_values(&self, name: &str) -> Vec<&str> {
        self.headers
            .iter()
            .filter(|(k, _)| k == name)
            .map(|(_, v)| v.as_str())
            .collect()
    }
}

/// A scripted server: request N gets `replies[N]`, and every request past the
/// end of the script gets the last reply. Returns the API base to point the
/// client at, and the record of what arrived.
async fn serve(replies: Vec<Reply>) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            let record = Arc::clone(&record);
            let replies = replies.clone();
            tokio::spawn(async move {
                let _ = handle(stream, &record, &replies).await;
            });
        }
    });
    (format!("http://{addr}/api/v10"), seen)
}

/// One request per connection: read it, record it, answer it, close.
async fn handle(
    mut stream: TcpStream,
    record: &Mutex<Vec<Seen>>,
    replies: &[Reply],
) -> std::io::Result<()> {
    let mut buf = Vec::new();
    let head_end = loop {
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            return Ok(());
        }
        buf.extend_from_slice(&chunk[..n]);
        if let Some(i) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
            break i + 4;
        }
    };
    let head = String::from_utf8_lossy(&buf[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let mut request_line = lines.next().unwrap_or("").split(' ');
    let method = request_line.next().unwrap_or("").to_string();
    let path = request_line.next().unwrap_or("").to_string();
    let headers: Vec<(String, String)> = lines
        .filter_map(|l| l.split_once(':'))
        .map(|(k, v)| (k.trim().to_ascii_lowercase(), v.trim().to_string()))
        .collect();

    // Read the body so the client is done writing before the answer.
    let length = headers
        .iter()
        .find(|(k, _)| k == "content-length")
        .and_then(|(_, v)| v.parse::<usize>().ok());
    let chunked = headers
        .iter()
        .any(|(k, v)| k == "transfer-encoding" && v.contains("chunked"));
    let mut body = buf[head_end..].to_vec();
    loop {
        let complete = match length {
            Some(len) => body.len() >= len,
            None if chunked => body.ends_with(b"0\r\n\r\n"),
            None => true,
        };
        if complete {
            break;
        }
        let mut chunk = [0u8; 4096];
        let n = stream.read(&mut chunk).await?;
        if n == 0 {
            break;
        }
        body.extend_from_slice(&chunk[..n]);
    }

    let index = {
        let mut seen = record.lock().unwrap();
        seen.push(Seen {
            method,
            path,
            headers,
            body: String::from_utf8_lossy(&body).into_owned(),
        });
        seen.len() - 1
    };
    let reply = replies
        .get(index)
        .or(replies.last())
        .cloned()
        .unwrap_or(Reply::Hangup);
    match reply {
        Reply::Hangup => stream.shutdown().await,
        Reply::Status(status, extra, text) => {
            let mut out = format!(
                "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                text.len()
            );
            if !text.is_empty() {
                out.push_str("Content-Type: application/json\r\n");
            }
            for (k, v) in extra {
                out.push_str(&format!("{k}: {v}\r\n"));
            }
            out.push_str("\r\n");
            out.push_str(text);
            stream.write_all(out.as_bytes()).await?;
            stream.shutdown().await
        }
    }
}

fn client(base: &str, policy: ResendPolicy) -> DiscordHttpClient {
    DiscordHttpClient::new("TOKEN", None, false)
        .with_api_base(base)
        .with_resend_policy(policy)
}

fn count(seen: &Mutex<Vec<Seen>>) -> usize {
    seen.lock().unwrap().len()
}

const OK_MESSAGE: &str = r#"{"id":"1"}"#;
const SERVER_ERROR: Reply = Reply::Status(502, Vec::new(), r#"{"message":"bad gateway"}"#);

/// A call can wait out two 2-second retries; nothing here should take longer.
const LIMIT: Duration = Duration::from_secs(20);

// ── POST: never sent twice when the outcome is unknown ─────────────────────

#[tokio::test]
async fn a_post_answered_with_a_server_error_is_sent_once() {
    let (base, seen) = serve(vec![SERVER_ERROR]).await;
    let http = client(&base, ResendPolicy::default());
    let result = timeout(
        LIMIT,
        http.post::<Value, _>(
            Route::CreateMessage { channel_id: 1 },
            json!({ "content": "hi" }),
        ),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(DiscordError::ServiceError { status: 502, .. })),
        "{result:?}"
    );
    assert_eq!(
        count(&seen),
        1,
        "a POST whose outcome is unknown must not be sent again"
    );
}

#[tokio::test]
async fn a_post_whose_connection_drops_is_sent_once() {
    let (base, seen) = serve(vec![Reply::Hangup]).await;
    let http = client(&base, ResendPolicy::default());
    let result = timeout(
        LIMIT,
        http.post::<Value, _>(
            Route::CreateMessage { channel_id: 1 },
            json!({ "content": "hi" }),
        ),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(DiscordError::Http(_))), "{result:?}");
    assert_eq!(
        count(&seen),
        1,
        "the dropped POST may already have been posted"
    );
}

#[tokio::test]
async fn a_patch_answered_with_a_server_error_is_sent_once() {
    let (base, seen) = serve(vec![SERVER_ERROR]).await;
    let http = client(&base, ResendPolicy::default());
    let result = timeout(
        LIMIT,
        http.patch::<Value, _>(Route::EditChannel { channel_id: 1 }, json!({ "name": "x" })),
    )
    .await
    .unwrap();
    assert!(result.is_err());
    assert_eq!(count(&seen), 1);
}

#[tokio::test]
async fn a_multipart_post_whose_connection_drops_is_sent_once() {
    let (base, seen) = serve(vec![Reply::Hangup]).await;
    let http = client(&base, ResendPolicy::default());
    let files = vec![CreateAttachment::bytes("a.txt", b"hello".to_vec())];
    let result = timeout(
        LIMIT,
        http.post_multipart::<Value>(
            Route::CreateMessage { channel_id: 1 },
            json!({ "content": "hi" }),
            files,
        ),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(DiscordError::Http(_))), "{result:?}");
    assert_eq!(count(&seen), 1);
}

// ── idempotent methods: sent again under the default policy only ──────────

#[tokio::test]
async fn a_get_answered_with_a_server_error_is_sent_again() {
    let (base, seen) = serve(vec![
        SERVER_ERROR,
        Reply::Status(200, Vec::new(), OK_MESSAGE),
    ])
    .await;
    let http = client(&base, ResendPolicy::default());
    let result = timeout(
        LIMIT,
        http.get::<Value>(Route::GetChannel { channel_id: 1 }),
    )
    .await
    .unwrap();
    assert_eq!(result.unwrap()["id"], "1");
    assert_eq!(count(&seen), 2);
}

#[tokio::test]
async fn under_never_a_get_answered_with_a_server_error_is_sent_once() {
    let (base, seen) = serve(vec![
        SERVER_ERROR,
        Reply::Status(200, Vec::new(), OK_MESSAGE),
    ])
    .await;
    let http = client(&base, ResendPolicy::Never);
    let result = timeout(
        LIMIT,
        http.get::<Value>(Route::GetChannel { channel_id: 1 }),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(DiscordError::ServiceError { status: 502, .. })),
        "{result:?}"
    );
    assert_eq!(count(&seen), 1);
}

// ── 429: Discord carried nothing out ────────────────────────────────────────

const RATE_LIMITED: Reply = Reply::Status(
    429,
    Vec::new(),
    r#"{"message":"You are being rate limited.","retry_after":0.01,"global":false}"#,
);

#[tokio::test]
async fn a_post_answered_429_is_waited_out_and_sent_again() {
    let (base, seen) = serve(vec![
        RATE_LIMITED,
        Reply::Status(200, Vec::new(), OK_MESSAGE),
    ])
    .await;
    let http = client(&base, ResendPolicy::default());
    let result = timeout(
        LIMIT,
        http.post::<Value, _>(
            Route::CreateMessage { channel_id: 1 },
            json!({ "content": "hi" }),
        ),
    )
    .await
    .unwrap();
    assert_eq!(result.unwrap()["id"], "1");
    assert_eq!(
        count(&seen),
        2,
        "a 429 means it was not posted, so sending again is safe"
    );
}

#[tokio::test]
async fn under_never_a_429_is_returned_not_waited_out() {
    let mut limited = RATE_LIMITED;
    if let Reply::Status(_, ref mut extra, _) = limited {
        extra.push(("retry-after", "7"));
    }
    let (base, seen) = serve(vec![limited, Reply::Status(200, Vec::new(), OK_MESSAGE)]).await;
    let http = client(&base, ResendPolicy::Never);
    let result = timeout(
        LIMIT,
        http.post::<Value, _>(
            Route::CreateMessage { channel_id: 1 },
            json!({ "content": "hi" }),
        ),
    )
    .await
    .unwrap();
    match result {
        Err(DiscordError::RateLimited { retry_after, .. }) => assert_eq!(retry_after, 7.0),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(count(&seen), 1);
}

#[tokio::test]
async fn under_never_a_multipart_429_is_returned() {
    let (base, seen) = serve(vec![
        RATE_LIMITED,
        Reply::Status(200, Vec::new(), OK_MESSAGE),
    ])
    .await;
    let http = client(&base, ResendPolicy::Never);
    let files = vec![CreateAttachment::bytes("a.txt", b"hello".to_vec())];
    let result = timeout(
        LIMIT,
        http.post_multipart::<Value>(Route::CreateMessage { channel_id: 1 }, json!({}), files),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(DiscordError::RateLimited { .. })),
        "{result:?}"
    );
    assert_eq!(count(&seen), 1);
}

// ── 204 ─────────────────────────────────────────────────────────────────────

#[tokio::test]
async fn a_put_answered_204_succeeds() {
    let (base, seen) = serve(vec![Reply::Status(204, Vec::new(), "")]).await;
    let http = client(&base, ResendPolicy::default());
    timeout(
        LIMIT,
        http.put::<(), _>(
            Route::PinMessage {
                channel_id: 1,
                message_id: 2,
            },
            json!({}),
        ),
    )
    .await
    .unwrap()
    .expect("a pin Discord carried out is a success");
    let seen = seen.lock().unwrap();
    assert_eq!(seen.len(), 1);
    assert_eq!(seen[0].method, "PUT");
    assert_eq!(seen[0].path, "/api/v10/channels/1/pins/2");
}

// ── the credential ──────────────────────────────────────────────────────────

#[tokio::test]
async fn a_replaced_credential_is_sent_by_the_next_request() {
    let (base, seen) = serve(vec![Reply::Status(200, Vec::new(), OK_MESSAGE)]).await;
    let headers = HashMap::from([
        ("Authorization".to_string(), "FIRST".to_string()),
        ("cookie".to_string(), "cf_clearance=A".to_string()),
    ]);
    let http = DiscordHttpClient::with_headers(headers, None, false)
        .unwrap()
        .with_api_base(&base);
    let clone = http.clone();

    http.get::<Value>(Route::GetChannel { channel_id: 1 })
        .await
        .unwrap();
    http.set_token("SECOND");
    clone
        .get::<Value>(Route::GetChannel { channel_id: 1 })
        .await
        .unwrap();
    assert!(http.replace_headers(HashMap::from([
        ("authorization".to_string(), "THIRD".to_string()),
        ("cookie".to_string(), "cf_clearance=B".to_string())
    ])));
    clone
        .get::<Value>(Route::GetChannel { channel_id: 1 })
        .await
        .unwrap();

    let seen = seen.lock().unwrap();
    let auth: Vec<Vec<&str>> = seen
        .iter()
        .map(|s| s.header_values("authorization"))
        .collect();
    assert_eq!(
        auth,
        vec![vec!["FIRST"], vec!["SECOND"], vec!["THIRD"]],
        "one authorization header per request, the current one"
    );
    let cookie: Vec<Vec<&str>> = seen.iter().map(|s| s.header_values("cookie")).collect();
    assert_eq!(
        cookie,
        vec![
            vec!["cf_clearance=A"],
            vec!["cf_clearance=A"],
            vec!["cf_clearance=B"]
        ],
        "set_token keeps the headers"
    );
}

#[tokio::test]
async fn a_multipart_post_carries_one_content_type_its_own() {
    let (base, seen) = serve(vec![Reply::Status(200, Vec::new(), OK_MESSAGE)]).await;
    let headers = HashMap::from([
        ("authorization".to_string(), "TOKEN".to_string()),
        ("content-type".to_string(), "application/json".to_string()),
    ]);
    let http = DiscordHttpClient::with_headers(headers, None, false)
        .unwrap()
        .with_api_base(&base);
    let files = vec![CreateAttachment::bytes("a.txt", b"hello".to_vec())];
    http.post_multipart::<Value>(
        Route::CreateMessage { channel_id: 1 },
        json!({ "content": "hi" }),
        files,
    )
    .await
    .unwrap();

    let seen = seen.lock().unwrap();
    let types = seen[0].header_values("content-type");
    assert_eq!(types.len(), 1, "{types:?}");
    assert!(
        types[0].starts_with("multipart/form-data; boundary="),
        "{types:?}"
    );
}

#[tokio::test]
async fn a_json_request_keeps_the_configured_content_type() {
    // Not the plain `application/json` reqwest would set by itself, so the
    // test tells "the configured header was sent" from "one was made up".
    let (base, seen) = serve(vec![Reply::Status(200, Vec::new(), OK_MESSAGE)]).await;
    let headers = HashMap::from([
        ("authorization".to_string(), "TOKEN".to_string()),
        (
            "content-type".to_string(),
            "application/json; charset=utf-8".to_string(),
        ),
    ]);
    let http = DiscordHttpClient::with_headers(headers, None, false)
        .unwrap()
        .with_api_base(&base);
    http.post::<Value, _>(
        Route::CreateMessage { channel_id: 1 },
        json!({ "content": "hi" }),
    )
    .await
    .unwrap();
    assert_eq!(
        seen.lock().unwrap()[0].header_values("content-type"),
        vec!["application/json; charset=utf-8"]
    );
}

// ── members-search: an unindexed guild is waited out, never an empty Ok ────

/// The HTTP client alone, enough for the `GuildOps` REST calls, and a
/// gateway if a test gives it one.
struct HttpContext {
    http: DiscordHttpClient,
    events: EventEmitter,
    gateway: Option<Gateway>,
}

impl DiscordContext for HttpContext {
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

fn http_context(base: &str) -> HttpContext {
    HttpContext {
        http: client(base, ResendPolicy::default()),
        events: EventEmitter::new(),
        gateway: None,
    }
}

const INDEX_NOT_READY: Reply = Reply::Status(
    202,
    Vec::new(),
    r#"{"message":"Index not yet available. Try again later","code":110000,"documents_indexed":0,"retry_after":0.01}"#,
);

#[tokio::test]
async fn members_search_waits_out_an_unindexed_guild() {
    let page = r#"{"guild_id":"1","members":[{"member":{"user":{"id":"10","username":"a","discriminator":"0"},"roles":[],"joined_at":"2021-01-01T00:00:00+00:00"}}],"page_result_count":1,"total_result_count":1}"#;
    let (base, seen) = serve(vec![INDEX_NOT_READY, Reply::Status(200, Vec::new(), page)]).await;
    let members = timeout(
        LIMIT,
        http_context(&base).get_full_guild_members(&GuildId::new(1), None),
    )
    .await
    .unwrap()
    .expect("the answer after the 202 is a page");
    assert_eq!(members.len(), 1);
    assert_eq!(members[0].user.as_ref().map(|u| u.id.as_str()), Some("10"));
    assert_eq!(count(&seen), 2, "one retry after the 202");
}

#[tokio::test]
async fn members_search_reports_an_index_that_stays_unavailable() {
    let (base, seen) = serve(vec![INDEX_NOT_READY]).await;
    let result = timeout(
        LIMIT,
        http_context(&base).get_full_guild_members(&GuildId::new(1), None),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(DiscordError::Other(_))), "{result:?}");
    assert_eq!(count(&seen), 5, "five attempts per page, then an error");

    let long_wait = r#"{"code":110000,"retry_after":31}"#;
    let (base, seen) = serve(vec![Reply::Status(202, Vec::new(), long_wait)]).await;
    let result = timeout(
        LIMIT,
        http_context(&base).get_full_guild_members(&GuildId::new(1), None),
    )
    .await
    .unwrap();
    assert!(matches!(result, Err(DiscordError::Other(_))), "{result:?}");
    assert_eq!(
        count(&seen),
        1,
        "a wait over 30 s is reported, not slept through"
    );
}

// ── Webhook tokens stay out of errors and logs ─────────────────────────────

const WEBHOOK_TOKEN: &str = "SECRET-WEBHOOK-TOKEN";

thread_local! {
    /// What the crate logged on this thread since `capture_logs`.
    static CAPTURED: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Appends log output to the calling thread's `CAPTURED`.
struct ThreadLog;

impl std::io::Write for ThreadLog {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        CAPTURED.with(|captured| captured.borrow_mut().extend_from_slice(buf));
        Ok(buf.len())
    }

    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

/// Starts capturing the crate's logs, down to `debug`, on this thread.
///
/// The subscriber is global and installed once: a per-test `set_default`
/// loses events when tests run in parallel, because tracing caches each
/// callsite's interest and the maximum level across all threads. Every
/// `#[tokio::test]` runs its own current-thread runtime on its own thread, so
/// the thread-local buffer holds exactly that test's logs.
fn capture_logs() {
    static INSTALL: Once = Once::new();
    INSTALL.call_once(|| {
        let subscriber = tracing_subscriber::fmt()
            .with_env_filter(tracing_subscriber::EnvFilter::new("discord_user=debug"))
            .with_ansi(false)
            .with_writer(|| ThreadLog)
            .finish();
        tracing::subscriber::set_global_default(subscriber)
            .expect("nothing else in this test binary sets a global subscriber");
    });
    CAPTURED.with(|captured| captured.borrow_mut().clear());
}

/// Executes a webhook against a server that fails it with `reply`, capturing
/// the crate's own logs down to `debug`. Returns the error and the logs.
async fn failed_webhook_call(reply: Reply) -> (DiscordError, String) {
    capture_logs();
    let (base, _seen) = serve(vec![reply]).await;
    let http = client(&base, ResendPolicy::default());
    let result = timeout(
        LIMIT,
        http.post::<Value, _>(
            Route::ExecuteWebhook {
                webhook_id: 1,
                token: WEBHOOK_TOKEN,
            },
            json!({ "content": "hi" }),
        ),
    )
    .await
    .unwrap();
    let error = result.expect_err("the server fails the call");
    let text = CAPTURED.with(|captured| String::from_utf8_lossy(&captured.borrow()).into_owned());
    (error, text)
}

/// `Display` and `Debug` of `error` and of every error in its `source()` chain.
fn error_chain(error: &DiscordError) -> String {
    let mut text = format!("{error} {error:?}");
    let mut source = std::error::Error::source(error);
    while let Some(inner) = source {
        text.push_str(&format!(" {inner} {inner:?}"));
        source = inner.source();
    }
    text
}

#[tokio::test]
async fn a_dropped_webhook_call_keeps_its_token_out_of_the_error_and_logs() {
    let (error, logs) = failed_webhook_call(Reply::Hangup).await;
    assert!(matches!(error, DiscordError::Http(_)), "{error:?}");
    let chain = error_chain(&error);
    assert!(
        !chain.contains(WEBHOOK_TOKEN),
        "the error chain shows the token: {chain}"
    );
    assert!(
        chain.contains("webhooks/1/:token"),
        "the redacted route stays for debugging: {chain}"
    );
    assert!(
        logs.contains("Request error"),
        "the failure is logged: {logs}"
    );
    assert!(
        !logs.contains(WEBHOOK_TOKEN),
        "the logs show the token: {logs}"
    );
}

#[tokio::test]
async fn a_rejected_webhook_call_keeps_its_token_out_of_the_logs() {
    let unknown_webhook = Reply::Status(
        404,
        Vec::new(),
        r#"{"message":"Unknown Webhook","code":10015}"#,
    );
    let (error, logs) = failed_webhook_call(unknown_webhook).await;
    assert!(
        !error_chain(&error).contains(WEBHOOK_TOKEN),
        "the error shows the token: {error:?}"
    );
    assert!(
        logs.contains("webhooks/1/:token"),
        "the warning names the redacted route: {logs}"
    );
    assert!(
        !logs.contains(WEBHOOK_TOKEN),
        "the logs show the token: {logs}"
    );
}

// ── Rate-limit buckets ──────────────────────────────────────────────────────

/// A 200 that leaves the bucket at zero until `reset_after` seconds from now.
/// The epoch reset is far in the future, as a local clock running slow
/// would read it.
fn exhausted(reset_after: &'static str) -> Reply {
    Reply::Status(
        200,
        vec![
            ("x-ratelimit-remaining", "0"),
            ("x-ratelimit-limit", "1"),
            ("x-ratelimit-reset-after", reset_after),
            ("x-ratelimit-reset", "99999999999"),
        ],
        OK_MESSAGE,
    )
}

#[tokio::test]
async fn a_bucket_left_at_zero_is_waited_out_by_its_reset_after() {
    let (base, seen) = serve(vec![
        exhausted("0.5"),
        Reply::Status(200, Vec::new(), OK_MESSAGE),
    ])
    .await;
    let http = client(&base, ResendPolicy::default());
    http.get::<Value>(Route::GetChannel { channel_id: 1 })
        .await
        .unwrap();
    let started = Instant::now();
    timeout(
        LIMIT,
        http.get::<Value>(Route::GetChannel { channel_id: 1 }),
    )
    .await
    .expect("the wait follows Reset-After, not the epoch")
    .unwrap();
    let waited = started.elapsed();
    assert!(waited >= Duration::from_millis(400), "{waited:?}");
    assert_eq!(count(&seen), 2);
}

#[tokio::test]
async fn a_bucket_reset_over_30_s_away_is_returned_without_sending() {
    let (base, seen) = serve(vec![exhausted("600")]).await;
    let http = client(&base, ResendPolicy::default());
    http.patch::<Value, _>(Route::EditChannel { channel_id: 1 }, json!({ "name": "a" }))
        .await
        .unwrap();
    let result = timeout(
        LIMIT,
        http.patch::<Value, _>(Route::EditChannel { channel_id: 1 }, json!({ "name": "b" })),
    )
    .await
    .expect("a 10-minute bucket is reported, not slept through");
    match result {
        Err(DiscordError::RateLimited { retry_after, .. }) => {
            assert!(retry_after > 30.0, "{retry_after}")
        }
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(count(&seen), 1, "the second PATCH is not sent");
}

/// A 429 that asks for a 60 s wait.
fn long_rate_limit() -> Reply {
    Reply::Status(
        429,
        vec![("retry-after", "60")],
        r#"{"message":"You are being rate limited.","retry_after":60,"global":false}"#,
    )
}

#[tokio::test]
async fn a_multipart_429_over_30_s_is_returned_not_slept_through() {
    let (base, seen) = serve(vec![long_rate_limit()]).await;
    let http = client(&base, ResendPolicy::default());
    let files = vec![CreateAttachment::bytes("a.txt", b"hello".to_vec())];
    let result = timeout(
        LIMIT,
        http.post_multipart::<Value>(Route::CreateMessage { channel_id: 1 }, json!({}), files),
    )
    .await
    .expect("a 60 s 429 is returned at once");
    match result {
        Err(DiscordError::RateLimited { retry_after, .. }) => assert_eq!(retry_after, 60.0),
        other => panic!("expected RateLimited, got {other:?}"),
    }
    assert_eq!(count(&seen), 1);

    let (base, seen) = serve(vec![long_rate_limit()]).await;
    let http = client(&base, ResendPolicy::default());
    let form = reqwest::multipart::Form::new().text("name", "sticker");
    let result = timeout(
        LIMIT,
        http.post_raw_multipart::<Value>("guilds/1/stickers".to_string(), form),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(DiscordError::RateLimited { retry_after, .. }) if retry_after == 60.0),
        "{result:?}"
    );
    assert_eq!(count(&seen), 1);
}

#[tokio::test]
async fn with_the_rate_limiter_disabled_a_multipart_429_is_returned() {
    let (base, seen) = serve(vec![
        RATE_LIMITED,
        Reply::Status(200, Vec::new(), OK_MESSAGE),
    ])
    .await;
    let http = DiscordHttpClient::new("TOKEN", None, true).with_api_base(&base);
    let files = vec![CreateAttachment::bytes("a.txt", b"hello".to_vec())];
    let result = timeout(
        LIMIT,
        http.post_multipart::<Value>(Route::CreateMessage { channel_id: 1 }, json!({}), files),
    )
    .await
    .unwrap();
    assert!(
        matches!(result, Err(DiscordError::RateLimited { .. })),
        "{result:?}"
    );
    assert_eq!(count(&seen), 1);
}

#[tokio::test]
async fn a_global_429_on_a_multipart_post_holds_other_routes() {
    let global = Reply::Status(
        429,
        vec![
            ("retry-after", "0.1"),
            ("x-ratelimit-global", "true"),
            ("x-ratelimit-scope", "global"),
        ],
        r#"{"message":"You are being rate limited.","retry_after":0.1,"global":true}"#,
    );
    let (base, seen) = serve(vec![global, Reply::Status(200, Vec::new(), OK_MESSAGE)]).await;
    let http = client(&base, ResendPolicy::default());
    let upload = {
        let http = http.clone();
        tokio::spawn(async move {
            let files = vec![CreateAttachment::bytes("a.txt", b"hello".to_vec())];
            http.post_multipart::<Value>(Route::CreateMessage { channel_id: 1 }, json!({}), files)
                .await
        })
    };
    // The 429 is in; give the upload a moment to take the global lock.
    timeout(LIMIT, async {
        while count(&seen) == 0 {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .unwrap();
    tokio::time::sleep(Duration::from_millis(300)).await;

    let started = Instant::now();
    timeout(
        LIMIT,
        http.get::<Value>(Route::GetChannel { channel_id: 2 }),
    )
    .await
    .unwrap()
    .unwrap();
    let held = started.elapsed();
    assert!(
        held >= Duration::from_secs(1),
        "the 2 s global wait should hold another route, held {held:?}"
    );
    timeout(LIMIT, upload).await.unwrap().unwrap().unwrap();
    assert_eq!(count(&seen), 3, "the upload is sent again after the wait");
}

// ── Error mapping ───────────────────────────────────────────────────────────

/// Removes role 3 from member 2 of guild 1 against a server that answers
/// `reply`, and returns the error.
async fn failed_delete(reply: Reply) -> DiscordError {
    let (base, _seen) = serve(vec![reply]).await;
    let http = client(&base, ResendPolicy::default());
    timeout(
        LIMIT,
        http.delete(Route::RemoveGuildMemberRole {
            guild_id: 1,
            user_id: 2,
            role_id: 3,
        }),
    )
    .await
    .unwrap()
    .expect_err("the server fails the call")
}

#[tokio::test]
async fn error_answers_keep_discords_code_and_name_the_right_resource() {
    let unknown_role = Reply::Status(
        404,
        Vec::new(),
        r#"{"message":"Unknown Role","code":10011}"#,
    );
    match failed_delete(unknown_role).await {
        DiscordError::NotFound {
            resource_type,
            id,
            code,
            message,
        } => assert_eq!(
            (resource_type.as_str(), id.as_str(), code, message.as_str()),
            ("role", "3", Some(10011), "Unknown Role")
        ),
        other => panic!("expected NotFound, got {other:?}"),
    }

    let missing = Reply::Status(
        403,
        Vec::new(),
        r#"{"message":"Missing Permissions","code":50013}"#,
    );
    match failed_delete(missing).await {
        DiscordError::PermissionDenied { permission, code } => assert_eq!(
            (permission.as_str(), code),
            ("Missing Permissions", Some(50013))
        ),
        other => panic!("expected PermissionDenied, got {other:?}"),
    }

    let unauthorized = Reply::Status(
        401,
        Vec::new(),
        r#"{"message":"401: Unauthorized","code":0}"#,
    );
    let error = failed_delete(unauthorized).await;
    assert!(matches!(error, DiscordError::InvalidToken), "{error:?}");

    let captcha = Reply::Status(
        400,
        Vec::new(),
        r#"{"captcha_key":["captcha-required"],"captcha_service":"hcaptcha"}"#,
    );
    let error = failed_delete(captcha).await;
    assert!(
        matches!(&error, DiscordError::CaptchaRequired { service } if service == "hcaptcha"),
        "{error:?}"
    );
}

#[tokio::test]
async fn a_multipart_403_maps_like_a_json_one() {
    let missing = Reply::Status(
        403,
        Vec::new(),
        r#"{"message":"Missing Permissions","code":50013}"#,
    );
    let (base, _seen) = serve(vec![missing]).await;
    let http = client(&base, ResendPolicy::default());
    let files = vec![CreateAttachment::bytes("a.txt", b"hello".to_vec())];
    let result = timeout(
        LIMIT,
        http.post_multipart::<Value>(Route::CreateMessage { channel_id: 1 }, json!({}), files),
    )
    .await
    .unwrap();
    assert!(
        matches!(
            result,
            Err(DiscordError::PermissionDenied {
                code: Some(50013),
                ..
            })
        ),
        "{result:?}"
    );
}

#[tokio::test]
async fn a_delete_that_finds_nothing_after_a_5xx_says_it_may_have_worked() {
    let unknown = Reply::Status(
        404,
        Vec::new(),
        r#"{"message":"Unknown Message","code":10008}"#,
    );
    let (base, seen) = serve(vec![SERVER_ERROR, unknown]).await;
    let http = client(&base, ResendPolicy::default());
    let result = timeout(
        LIMIT,
        http.delete(Route::DeleteMessage {
            channel_id: 1,
            message_id: 2,
        }),
    )
    .await
    .unwrap();
    match result {
        Err(DiscordError::Context { context, source }) => {
            assert!(context.contains("may have carried it out"), "{context}");
            assert!(
                matches!(
                    *source,
                    DiscordError::NotFound {
                        code: Some(10008),
                        ..
                    }
                ),
                "{source:?}"
            );
        }
        other => panic!("expected the 404 with its context, got {other:?}"),
    }
    assert_eq!(count(&seen), 2);
}

// ── Builder settings that reach the REST client ────────────────────────────

#[tokio::test]
async fn the_builder_fingerprint_headers_reach_rest_requests() {
    let (base, seen) = serve(vec![Reply::Status(200, Vec::new(), OK_MESSAGE)]).await;
    let user = DiscordUserBuilder::new()
        .token("TOKEN")
        .super_properties("eyJvcyI6IldpbmRvd3MifQ==")
        .timezone("Asia/Ho_Chi_Minh")
        .build()
        .unwrap();
    let http = user.http().clone().with_api_base(&base);
    http.get::<Value>(Route::GetChannel { channel_id: 1 })
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(
        seen[0].header_values("x-super-properties"),
        vec!["eyJvcyI6IldpbmRvd3MifQ=="]
    );
    assert_eq!(
        seen[0].header_values("x-discord-timezone"),
        vec!["Asia/Ho_Chi_Minh"]
    );
}

#[test]
fn a_bad_proxy_url_fails_the_build() {
    let result = DiscordUserBuilder::new()
        .token("TOKEN")
        .proxy("http://[::1")
        .build();
    assert!(
        matches!(result, Err(DiscordError::InvalidRequest(_))),
        "a proxy that cannot be used must not fall back to a direct connection"
    );
    assert!(DiscordUserBuilder::new()
        .token("TOKEN")
        .proxy("http://127.0.0.1:8080")
        .build()
        .is_ok());
}

// ── Operation wrappers: routes, audit-log reasons and paging ───────────────

const NO_CONTENT: Reply = Reply::Status(204, Vec::new(), "");

/// A 200 reply whose body is built at run time.
fn reply_json(body: Value) -> Reply {
    Reply::Status(
        200,
        Vec::new(),
        Box::leak(body.to_string().into_boxed_str()),
    )
}

/// `METHOD path` of every request, in arrival order.
fn requests(seen: &Mutex<Vec<Seen>>) -> Vec<String> {
    seen.lock()
        .unwrap()
        .iter()
        .map(|s| format!("{} {}", s.method, s.path))
        .collect()
}

fn user(id: u64) -> Value {
    json!({ "id": id.to_string(), "username": "u", "discriminator": "0" })
}

#[tokio::test]
async fn a_ban_reason_goes_in_the_audit_log_header_not_the_body() {
    let (base, seen) = serve(vec![NO_CONTENT]).await;
    http_context(&base)
        .ban_with_reason(&GuildId::new(1), &UserId::new(2), 60, "spam bot")
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].method, "PUT");
    assert_eq!(seen[0].path, "/api/v10/guilds/1/bans/2");
    assert_eq!(
        seen[0].header_values("x-audit-log-reason"),
        vec!["spam%20bot"]
    );
    let body: Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body, json!({ "delete_message_seconds": 60 }));
}

#[tokio::test]
async fn a_bulk_ban_reason_goes_in_the_audit_log_header() {
    let (base, seen) = serve(vec![reply_json(
        json!({ "banned_users": ["2"], "failed_users": [] }),
    )])
    .await;
    http_context(&base)
        .bulk_ban(&GuildId::new(1), vec!["2".to_string()], None, Some("raid"))
        .await
        .unwrap();
    let seen = seen.lock().unwrap();
    assert_eq!(seen[0].path, "/api/v10/guilds/1/bulk-ban");
    assert_eq!(seen[0].header_values("x-audit-log-reason"), vec!["raid"]);
    let body: Value = serde_json::from_str(&seen[0].body).unwrap();
    assert_eq!(body, json!({ "user_ids": ["2"] }));
}

#[tokio::test]
async fn a_bulk_ban_over_200_ids_is_refused_unsent() {
    let (base, seen) = serve(vec![NO_CONTENT]).await;
    let ids: Vec<String> = (1..=201).map(|id: u64| id.to_string()).collect();
    let result = http_context(&base)
        .bulk_ban(&GuildId::new(1), ids, None, None)
        .await;
    assert!(
        matches!(result, Err(DiscordError::InvalidRequest(_))),
        "{result:?}"
    );
    assert_eq!(
        count(&seen),
        0,
        "the extra ids must not be dropped silently"
    );
}

#[tokio::test]
async fn bans_are_paged_past_discords_1000_per_request() {
    let ban = |id: u64| json!({ "reason": null, "user": user(id) });
    let first: Vec<Value> = (1..=1000).map(ban).collect();
    let (base, seen) = serve(vec![
        reply_json(json!(first)),
        reply_json(json!([ban(1001)])),
    ])
    .await;
    let bans = http_context(&base)
        .get_bans(&GuildId::new(1))
        .await
        .unwrap();
    assert_eq!(bans.len(), 1001);
    assert_eq!(
        requests(&seen),
        vec![
            "GET /api/v10/guilds/1/bans?limit=1000",
            "GET /api/v10/guilds/1/bans?after=1000&limit=1000",
        ]
    );
}

#[tokio::test]
async fn poll_voters_are_paged_past_the_first_page() {
    let first: Vec<Value> = (1..=100).map(user).collect();
    let (base, seen) = serve(vec![
        reply_json(json!({ "users": first })),
        reply_json(json!({ "users": [user(101)] })),
    ])
    .await;
    let voters = http_context(&base)
        .get_poll_answer_voters(&ChannelId::new(1), &MessageId::new(2), 3)
        .await
        .unwrap();
    assert_eq!(voters["users"].as_array().map(Vec::len), Some(101));
    assert_eq!(
        requests(&seen),
        vec![
            "GET /api/v10/channels/1/polls/2/answers/3?limit=100",
            "GET /api/v10/channels/1/polls/2/answers/3?after=100&limit=100",
        ]
    );
}

#[tokio::test]
async fn scheduled_event_lists_send_their_query() {
    let subscriber = json!({ "guild_scheduled_event_id": "5", "user": user(7) });
    let (base, seen) = serve(vec![reply_json(json!([subscriber])), reply_json(json!([]))]).await;
    let context = http_context(&base);
    let users = context
        .get_guild_scheduled_event_users(&GuildId::new(1), &ScheduledEventId::new(5))
        .await
        .unwrap();
    assert_eq!(users.len(), 1);
    context
        .get_guild_scheduled_events(&GuildId::new(1), true)
        .await
        .unwrap();
    assert_eq!(
        requests(&seen),
        vec![
            "GET /api/v10/guilds/1/scheduled-events/5/users?limit=100",
            "GET /api/v10/guilds/1/scheduled-events?with_user_count=true",
        ]
    );
}

#[tokio::test]
async fn thread_members_sent_whole_are_not_kept_twice() {
    // API v10 without `with_member` ignores `after` and sends every member.
    let member = |id: u64| json!({ "user_id": id.to_string(), "join_timestamp": "2021-01-01T00:00:00+00:00", "flags": 0 });
    let all: Vec<Value> = (1..=150).map(member).collect();
    let (base, seen) = serve(vec![reply_json(json!(all))]).await;
    let members = http_context(&base)
        .get_thread_members(&ChannelId::new(1))
        .await
        .unwrap();
    assert_eq!(members.len(), 150);
    assert_eq!(
        requests(&seen),
        vec![
            "GET /api/v10/channels/1/thread-members?limit=100",
            "GET /api/v10/channels/1/thread-members?after=150&limit=100",
        ]
    );
}

#[tokio::test]
async fn a_thread_member_keeps_its_guild_member() {
    let body = json!({
        "user_id": "2",
        "join_timestamp": "2021-01-01T00:00:00+00:00",
        "flags": 0,
        "member": { "user": user(2), "roles": [], "joined_at": "2021-01-01T00:00:00+00:00" },
    });
    let (base, _seen) = serve(vec![reply_json(body)]).await;
    let member = http_context(&base)
        .get_thread_member(&ChannelId::new(1), &UserId::new(2), true)
        .await
        .unwrap();
    let guild_member = member.member.expect("with_member data must be kept");
    assert_eq!(guild_member.user.map(|u| u.id), Some("2".to_string()));
}

#[tokio::test]
async fn guild_soundboard_sounds_are_read_from_items() {
    let body = json!({ "items": [{
        "name": "Yay", "sound_id": "1", "volume": 1, "emoji_id": null,
        "emoji_name": null, "guild_id": "1", "available": true,
    }] });
    let (base, _seen) = serve(vec![reply_json(body)]).await;
    let sounds = http_context(&base)
        .get_guild_soundboard_sounds(&GuildId::new(1))
        .await
        .unwrap();
    assert_eq!(sounds.len(), 1);
    assert_eq!(sounds[0].name, "Yay");
}

#[tokio::test]
async fn lobby_bulk_update_and_unlink_use_the_documented_routes() {
    let lobby = json!({ "id": "1", "application_id": "2", "members": [] });
    let (base, seen) = serve(vec![reply_json(json!([{ "id": "5" }])), reply_json(lobby)]).await;
    let context = http_context(&base);
    let request = |count: usize| BulkUpdateLobbyMembersRequest {
        members: vec![json!({ "id": "5" }); count],
    };
    let members = context
        .bulk_update_lobby_members(1, request(1))
        .await
        .unwrap();
    assert_eq!(members.len(), 1);
    context.unlink_channel_from_lobby(1).await.unwrap();
    for count in [0, 26] {
        let result = context.bulk_update_lobby_members(1, request(count)).await;
        assert!(
            matches!(result, Err(DiscordError::InvalidRequest(_))),
            "{count} entries: {result:?}"
        );
    }
    assert_eq!(
        requests(&seen),
        vec![
            "POST /api/v10/lobbies/1/members/bulk",
            "PATCH /api/v10/lobbies/1/channel-linking",
        ]
    );
    assert_eq!(seen.lock().unwrap()[1].body, "{}");
}

#[tokio::test]
async fn a_custom_status_keeps_the_stored_status_settings() {
    let stored = PreloadedUserSettings::with_status(
        StatusSettings::new("online")
            .with_show_current_game(true)
            .with_status_created_at(5),
    )
    .to_base64();
    let settings = reply_json(json!({ "settings": stored }));
    let (base, seen) = serve(vec![settings.clone(), settings]).await;
    http_context(&base)
        .set_custom_status(UserStatus::Online, Some("Working"), Some(9_000))
        .await
        .unwrap();
    assert_eq!(
        requests(&seen),
        vec![
            "GET /api/v10/users/@me/settings-proto/1",
            "PATCH /api/v10/users/@me/settings-proto/1",
        ]
    );
    let body: Value = serde_json::from_str(&seen.lock().unwrap()[1].body).unwrap();
    let sent = PreloadedUserSettings::from_base64(body["settings"].as_str().unwrap())
        .unwrap()
        .status
        .expect("the PATCH carries the status settings");
    assert_eq!(
        sent.show_current_game,
        Some(true),
        "activity sharing must stay as stored"
    );
    assert_eq!(sent.status_created_at_ms, Some(5));
    assert_eq!(sent.status_expires_at_ms, None);
    let custom = sent.custom_status.expect("the custom status is sent");
    assert_eq!(custom.text, "Working");
    assert_eq!(custom.expires_at_ms, Some(9_000));
}

/// The status settings a settings-proto PATCH carries.
fn patched_status(seen: &Mutex<Vec<Seen>>) -> StatusSettings {
    let body: Value = serde_json::from_str(&seen.lock().unwrap()[1].body).unwrap();
    PreloadedUserSettings::from_base64(body["settings"].as_str().unwrap())
        .unwrap()
        .status
        .expect("the PATCH carries the status settings")
}

#[tokio::test]
async fn clearing_the_custom_status_keeps_the_stored_status() {
    let stored = PreloadedUserSettings::with_status(
        StatusSettings::new("dnd")
            .with_custom_status(CustomStatus::new("busy"))
            .with_status_expires_at(2_000)
            .with_status_created_at(1_000),
    )
    .to_base64();
    let settings = reply_json(json!({ "settings": stored }));
    let (base, seen) = serve(vec![settings.clone(), settings]).await;
    http_context(&base).clear_custom_status().await.unwrap();
    let sent = patched_status(&seen);
    assert_eq!(sent.status, "dnd", "clearing must not switch dnd to online");
    assert_eq!(sent.status_expires_at_ms, Some(2_000));
    assert_eq!(sent.status_created_at_ms, Some(1_000));
    assert_eq!(sent.custom_status, None);
}

#[tokio::test]
async fn a_stopped_gateway_does_not_keep_a_custom_status_from_being_stored() {
    let stored = PreloadedUserSettings::with_status(StatusSettings::new("online")).to_base64();
    let settings = reply_json(json!({ "settings": stored }));
    let (base, seen) = serve(vec![settings.clone(), settings]).await;
    // Never connected: `update_presence` answers NotInitialized, as it does
    // once the supervisor has stopped.
    let (gateway, _rx) = Gateway::new("test-token".to_string(), UserStatus::Online, 1);
    let context = HttpContext {
        gateway: Some(gateway),
        ..http_context(&base)
    };
    context
        .set_custom_status(UserStatus::Idle, Some("away"), None)
        .await
        .unwrap();
    let sent = patched_status(&seen);
    assert_eq!(sent.status, "idle");
    assert_eq!(sent.custom_status.map(|c| c.text).as_deref(), Some("away"));
}
