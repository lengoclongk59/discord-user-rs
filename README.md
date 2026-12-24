# discord-user

A Discord self-bot client library for Rust. Connects to Discord as a **user account** (not a bot token) via the WebSocket gateway and REST API.

> **Warning:** Self-botting violates [Discord's Terms of Service](https://discord.com/terms). Use at your own risk.

## Features

- WebSocket gateway connection with automatic reconnection
- Embeddable gateway: caller hooks for credentials, IDENTIFY, close policy and reconnect pacing, plus an ordered stream of raw frames (`Gateway::with_hooks`, `Gateway::frames`)
- Rate-limit-aware HTTP client
- Typed event system with RAII subscription guards
- Message, relationship, channel, guild, and status operations
- Fluent message/embed builder API
- Custom status persistence via Discord's protobuf settings API
- Optional `discord` CLI client (feature `cli`) with a local SQLite message archive

## Usage

Add to your `Cargo.toml`:

```toml
[dependencies]
discord-user-rs = "0.7"
tokio = { version = "1", features = ["full"] }
```

### Connect and listen for messages

```rust
use discord_user::{DiscordUser, UserStatus};

#[tokio::main]
async fn main() -> discord_user::Result<()> {
    let mut client = DiscordUser::new("your-user-token")
        .with_status(UserStatus::Online);

    client.init().await?;

    // Listen for incoming messages
    let _sub = client.on_message_create(|event| {
        let msg = &event.message;
        println!("[{}] {}: {}", msg.channel_id, msg.author.username, msg.content);
    }).await;

    // Keep alive
    tokio::signal::ctrl_c().await.unwrap();
    client.disconnect().await;
    Ok(())
}
```

### Send a message

```rust
use discord_user::{DiscordUser, UserStatus};
use discord_user::operations::MessageOps;

let mut client = DiscordUser::new(token).with_status(UserStatus::Online);
client.init().await?;

// Simple send
client.send_message(&channel_id, "Hello!", None).await?;

// Fluent builder with embed
client.message()
    .channel("123456789")
    .content("Check this out")
    .embed(|e| e
        .title("My Embed")
        .description("Some description")
        .color(0x00FF00))
    .send()
    .await?;
```

### Manage relationships

```rust
use discord_user::operations::RelationshipOps;
use discord_user::RelationshipType;

// Get friend list
let relationships = client.get_my_relationship().await?;

// Send friend request
client.send_friend_request("username", None).await?;

// Accept an incoming request (`user_id: &UserId`)
client.add_relationship(&user_id, RelationshipType::Friend).await?;
```

### Set status

```rust
use discord_user::{UserStatus, operations::StatusOps};

// Online/Idle/DnD/Invisible
client.set_status(UserStatus::DoNotDisturb).await?;

// Custom status text (persisted via protobuf settings API)
client.set_custom_status(UserStatus::Online, Some("Working"), None).await?;

// Custom status with an emoji, live over the gateway (unicode or `name:id`)
client.set_custom_status_with_emoji(UserStatus::Online, Some("Working"), Some("🎮"), None).await?;

// Clear custom status
client.clear_custom_status().await?;
```

### Builder pattern

```rust
use discord_user::{DiscordUserBuilder, UserStatus};

let mut client = DiscordUserBuilder::new()
    .token("your-token")
    .status(UserStatus::Invisible)
    .max_reconnect_attempts(10)
    .event_buffer_size(512)
    .build()?;

client.init().await?;
```

## Cargo features

| Feature | Default | What it adds |
|---|---|---|
| `collector` | yes | Stream-based event collectors (`MessageCollector`, …) |
| `builder` | yes | Type-state message builder helpers |
| `cache` | yes | In-memory event-driven cache and `CacheHttp` |
| `framework` | yes | Prefix-command framework with before/after hooks |
| `simd_json` | no | simd-json for gateway frames (AVX2/SSE4.2 detected at run time, scalar otherwise); API unchanged |
| `cli` | no | The `discord` binary (see below) |

## Event System

Events are dispatched from the gateway and consumed via typed handlers. Each `on_*` call returns an `EventSubscription` that auto-unsubscribes on drop.

| Method | Event |
|---|---|
| `on_message_create/update/delete/delete_bulk` | `MESSAGE_CREATE`, `MESSAGE_UPDATE`, `MESSAGE_DELETE`, `MESSAGE_DELETE_BULK` |
| `on_reaction_add/remove/remove_all/remove_emoji` | `MESSAGE_REACTION_*` |
| `on_typing_start` | `TYPING_START` |
| `on_presence_update` | `PRESENCE_UPDATE` |
| `on_relationship_add/remove` | `RELATIONSHIP_ADD`, `RELATIONSHIP_REMOVE` |
| `on_voice_state_update` | `VOICE_STATE_UPDATE` |
| `on_channel_create/update/delete/pins_update` | `CHANNEL_*`, `CHANNEL_PINS_UPDATE` |
| `on_guild_create/update/delete` | `GUILD_*` |
| `on_guild_member_add/remove/update` | `GUILD_MEMBER_*` |
| `on_guild_member_list_update` | `GUILD_MEMBER_LIST_UPDATE` (after `Gateway::subscribe_guild` or `request_lazy_guild`) |
| `on_guild_role_create/update/delete` | `GUILD_ROLE_*` |
| `on_guild_ban_add/remove` | `GUILD_BAN_*` |
| `on_thread_create/update/delete/list_sync` | `THREAD_*`, `THREAD_LIST_SYNC` |
| `on_thread_member_update` | `THREAD_MEMBER_UPDATE` |
| `on_thread_member_list_update` | `THREAD_MEMBER_LIST_UPDATE` (for threads a subscription names) |
| `on_user_update` | `USER_UPDATE` |
| `on_interaction_create` | `INTERACTION_CREATE` |
| `on_typed_event` | All events via `TypedEvent` enum |
| `on_typed_event_ordered` | One event type, typed, run inside the dispatch in gateway order (must return at once) |

For events without a typed handler, use the raw emitter: `client.events().on_event("NAME", ...)` or `client.events().on_any_event(...)` (`DiscordContext::events`).

## Operations

All operation traits are automatically implemented for any type implementing `DiscordContext`.

| Trait | Import |
|---|---|
| `MessageOps` | `discord_user::operations::MessageOps` |
| `RelationshipOps` | `discord_user::operations::RelationshipOps` |
| `ChannelOps` | `discord_user::operations::ChannelOps` |
| `GuildOps` | `discord_user::operations::GuildOps` |
| `StatusOps` | `discord_user::operations::StatusOps` |
| `ThreadOps` | `discord_user::operations::ThreadOps` |
| `WebhookOps` | `discord_user::operations::WebhookOps` |
| `VoiceOps` | `discord_user::operations::VoiceOps` |
| `StageOps` | `discord_user::operations::StageOps` |
| `ApplicationOps` | `discord_user::operations::ApplicationOps` |
| `AutoModerationOps` | `discord_user::operations::AutoModerationOps` |
| `ScheduledEventOps` | `discord_user::operations::ScheduledEventOps` |
| `SoundboardOps` | `discord_user::operations::SoundboardOps` |
| `SlashCommandOps` | `discord_user::operations::SlashCommandOps` |
| `EntitlementOps` | `discord_user::operations::EntitlementOps` |
| `SkuOps` | `discord_user::operations::SkuOps` |
| `SubscriptionOps` | `discord_user::operations::SubscriptionOps` |
| `LobbyOps` | `discord_user::operations::LobbyOps` |
| `RoleConnectionOps` | `discord_user::operations::RoleConnectionOps` |

## CLI (`discord` binary)

The crate also ships a full-featured Discord **client CLI** behind the `cli` feature — send/edit/react, threads, roles, bans, invites, webhooks, presence, and a local SQLite archive that `search`/`stats`/`export`/`timeline` query offline.

```bash
cargo install discord-user-rs --features cli --bin discord
# or, from a clone:
cargo build --release --features cli --bin discord
```

```bash
discord auth --save            # discover the local token, write ./.env
discord status                 # verify it
discord dc sync-all -n 500     # archive every guild + text channel
discord search "deadline"      # query the archive, offline
discord dc send <channel> "hello"
```

On Linux, `auth` reads the active token from Discord stable, PTB, or Canary desktop Local Storage (including Flatpak and the stable Snap install). It respects `XDG_CONFIG_HOME`, opens a private temporary copy of LevelDB, and validates the token with Discord before optionally saving it. Browser profiles and encrypted token formats are not supported; use `DISCORD_TOKEN` or `--token` for those. If storage is changing during discovery, close Discord and retry.

The token is resolved from `--token`, then `$DISCORD_TOKEN`, then `./.env` (current directory only — parent directories are deliberately not walked).

The archive path is `--db`, then `$DISCORD_DB`, then `~/.discord/discord.db` (`%USERPROFILE%\.discord\discord.db` on Windows); the directory is created on first use, a leading `~` is expanded in either override, and a directory or archive the CLI creates itself is made owner-only (`0700`/`0600`) since it holds message bodies. `DISCORD_DB` is read from the environment only — unlike `DISCORD_TOKEN`, it is not picked up from `.env`. Versions up to 0.6.1 defaulted to `./discord.db`, relative to the working directory — the CLI warns when it finds a stranded `./discord.db`, so move it to the new location or set `$DISCORD_DB` to keep using it.

`SKILL.md` documents every subcommand.

## Notes

- **Gateway:** Discord API v9, gateway `wss://gateway.discord.gg` (a RESUME goes to the `resume_gateway_url` READY names). The client build number is fetched from Discord's login page at connect time and falls back to a built-in value if that fails. The gateway runs uncompressed by default; `Gateway::with_compression(CompressionKind::Zlib)` negotiates `zlib-stream` transport compression. `zstd-stream` is not supported.
- **HTTP:** Parses `X-RateLimit-*` headers and makes at most 5 attempts per request. A 429 is waited out and re-sent; after a 5xx or transport failure only idempotent methods (GET, HEAD, OPTIONS, PUT, DELETE) are re-sent, so a POST or PATCH is never sent twice (`ResendPolicy`). User-Agent mimics Chrome.
- **Logging:** Uses the `tracing` crate. Initialize a subscriber (e.g. `tracing-subscriber`) to see logs.
