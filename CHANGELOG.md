# Changelog

## Unreleased

### Added — CLI

- Linux `auth` / `auth --save` discovers the active Discord desktop token from
  a private LevelDB copy, including compressed records, and validates it via
  Discord. Supports stable/PTB/Canary, XDG config, Flatpak and stable Snap.

### Fixed — CLI

- `auth` moves on to the next stored token only when Discord rejects one
  (401/403). A 429, 5xx or network error now stops discovery instead of
  saving a token from another install or account; this applies to Windows too.
- `auth --save` refuses to rewrite a `.env` it cannot read as UTF-8 text
  (for example UTF-16 from PowerShell 5.1) instead of replacing it with a
  single `DISCORD_TOKEN` line and losing every other line.
- `auth --save` replaces a `DISCORD_TOKEN` line behind a UTF-8 BOM or an
  `export ` prefix. It used to append a second line, and the old token kept
  winning because dotenvy keeps the first definition.
- `dc tail` on a channel with an archive stores every message since the last
  sync before it stores live ones, and prints the last `-n` of them. It used
  to fetch only `-n` (default 20) after the cursor and then store live
  messages, which moved the cursor `dc sync` resumes from past everything in
  between, so those messages were never archived. It also waits for READY
  before the snapshot, so a message posted while the gateway connects is
  not missed by both.
- `dc tail` fetches what was posted while the gateway reconnected when the
  session could not be resumed (Discord replays nothing then), before it
  stores live messages again. It used to store them right away, which moved
  the `dc sync` cursor past the outage, so those messages were never
  archived.
- `dc tail` stops with an error, pointing to `dc sync`, at the first archive
  write that fails. A failed write used to be logged while later messages
  were stored past the lost one, and when the writer could not open the
  archive, tail went on as if it were archiving.
- `dc presence set` IDENTIFYs with the requested status, so the account is no
  longer shown online for a moment before the update.
- Text from Discord is printed with its control characters escaped. Message
  bodies, names, table cells, status lines, `dc tail`, `today`, the text
  export and the `--json` output used to pass ESC, CSI and OSC sequences
  through, so any member of a shared channel could clear the screen, fake
  lines or write the clipboard of a user reading it. Control characters other
  than newline and tab, C1 controls and bidi overrides now show as `\u{..}`
  (`\uXXXX` in JSON, which decodes to the same text). This covers the JSON
  export and the guild, channel and thread names in the `sync-all` progress
  bar too. The YAML export escapes control characters itself; YAML has no
  escape for a bidi override outside double quotes, so those show as
  `\u{..}` only when the export is written to a terminal.
- Windows `auth` / `auth --save` reads the current `token` key from a private
  copy of the LevelDB, as Linux does, and decrypts that. It used to try every
  encrypted value in the raw files, stale ones and other signed-in accounts'
  tokens included, in byte order, and saved the first that Discord accepted,
  which could be another account. The raw scan is now only the fallback when
  the copy cannot be read or has no token, and says so. A copy that cannot
  be removed afterwards is reported, and the token read from it is used.
- `export` writes every stored message of the channel. It used to keep only
  the newest 100,000 and still report success. It also no longer fails with
  "Cannot verify output path safety" for a new file in the current directory
  (`-o out.json`).
- `export` refuses the Windows system directories again: `canonicalize`
  returns `\\?\C:\…` there, which the check never matched. Paths are compared
  by whole components, so `/etcetera` is no longer taken for `/etc`, and the
  check runs before the overwrite prompt.
- `dc download` asks Discord for fresh attachment URLs
  (`POST /attachments/refresh-urls`) before downloading. Stored CDN URLs are
  signed and expire about a day after a sync, so older archives failed with
  HTTP 404; without a token, or when the call fails, it warns and uses the
  stored URLs. Links found in message text keep their query string, which is
  the signature; it used to be cut off.
- `purge` also deletes the channel's attachment rows (file names and URLs)
  and its `dc history` cursor, merges the search index so it no longer holds
  the words of the deleted messages, zeroes the freed pages and truncates
  the WAL; when another process keeps the WAL in use, it says the deleted
  text stays there until a later checkpoint. The cursor made a re-archived
  channel resume behind messages that were never fetched again. A channel
  with no messages left loses its cursor too, so one purged by an older
  release is fixed by purging it again.
- `dc tail` no longer loses an edit or a delete that reaches the archive
  before the message itself. Each listener runs as its own task, so the
  order is not the gateway's; a change for a message not stored yet is held
  (up to 1,000) and applied when the message is stored. For the same reason
  an edit older than the stored one, or one that arrives after the delete,
  is ignored; it used to overwrite the newer text or the `[deleted]` mark.
- `dc tail` stores an edited message with its `[attachment: …]` and
  `[embed: …]` lines rebuilt from the update, as a synced message has them.
  An edit used to replace them with the bare text, for good. A live message
  now gets its embed lines too, and a link preview Discord adds is no longer
  printed as `[edited]`.
- `dc tail` also keeps the `[forwarded] …`, `[sticker: …]` and `[poll: …]`
  lines of an edited message. The typed update had no snapshots, stickers or
  poll, so an edit of a forward, a sticker or a poll removed those lines.
- The search index of an existing archive is rebuilt once, on the upgrade to
  schema version 5. Archives created before the index (version 1 or 2) and
  archives an older release upgraded (version 3 or 4) never had the messages
  stored before it indexed, so `search` never found them and a later edit or
  purge of one corrupted the index; the rebuild repairs that too.
- `dc history`, `dc sync` and `sync-all` store each page of messages before
  they request the next, and `dc history` moves its resume cursor with every
  page. A failure part-way (a long 429, repeated 5xx, a timeout) or Ctrl+C
  used to throw away every page already fetched and leave the cursor where
  it was, so a long backfill that failed near the end started over. The
  error now says how many new messages were stored. In `sync-all` a failed
  archive write still stops the run. The first `dc sync` or `sync-all` of a
  channel walks backward from the newest message too, so it moves the
  `dc history` cursor the same way, and when it stops early (an error or
  `-n`) it points to `dc history` for the older messages. A later sync
  resumes after the newest stored message and never fetches them; the
  warnings used to say to re-run the sync.
- `dc sync`, `dc history`, `dc tail` and `dc pins` take the channel's guild
  from `GET /channels/{id}` and make one more request for its name. They used
  to fetch the channel list of every joined guild: a thread never matched, so
  thread messages were archived without a guild, a DM cost one request per
  guild, and a failed request for the owning guild was skipped silently.
  When only the guild's name cannot be fetched, the rows keep the guild id
  and channel name, with a warning.
- `dc send` and `dc edit` count Discord's 2,000-character limit in
  characters. They counted UTF-8 bytes and refused, for example, a
  1,000-character Vietnamese or CJK message before sending it.
- `dc send --nonce` also sends `enforce_nonce`, so a retry with the same nonce
  gets the existing message back instead of posting a second one, and a nonce
  over 25 characters is refused. Without it Discord only echoed the nonce.
- `dc send --file` no longer refuses files over 25 MB. Discord's upload limit
  depends on the account's Nitro plan and the guild's boosts, so Discord's own
  error now reports a file that is too large. A file over 500 MiB, the most
  any plan allows, is still refused before it is read into memory.
- `sync-all` requests history only for text and announcement channels the
  account can see. It also asked for forum channels, which hold only threads
  (synced separately), and for channels Discord marks as hidden from the
  account, printing an error for each on every run. A channel where only
  Read Message History is denied is still requested.
- A guild name given to `dc channels`, `dc info`, `dc search` and the other
  guild commands picks the guild with exactly that name (ignoring case)
  before looking for names that contain it. With "Rust" and "Rust Vietnam",
  `rust` used to fail with "2 guilds match".
- `dc thread archive` without `--locked` leaves the thread's lock as it is. It
  sent `locked: false`, which unlocked a thread a moderator had locked.
- `dc notify channel` sends `channel_overrides` as an object keyed by channel
  id, the shape the settings endpoint takes. It sent an array.
- With `--json`, `dc emojis`, `stickers`, `members`, `relationships`,
  `threads`, `events`, `audit`, `pins` and `roles` print `[]` for an empty
  result instead of nothing. Confirmation prompts are written to stderr; they
  went to stdout, in front of the JSON.
- `dc search` pages with `offset` up to `-n`; Discord returns at most 25
  results per request, and the command used to stop there without saying so.
  A search by `--channel`, `--before` or `--after` alone is accepted. While
  Discord is still indexing a guild (HTTP 202, code 110000), the search waits
  `retry_after` up to three times and then says the index is not ready; it
  used to fail with "missing field `messages`".
- `dc automod edit` with `--keyword`, `--preset` or `--mention-limit` reads the
  rule first and sends its trigger metadata back with only those keys
  changed. It sent only the given keys, which could clear the rule's regex
  patterns, allow list and raid protection.
- Forwarded messages are archived with the forwarded text and files
  (`[forwarded] …`, and the attachments for `dc download`), sticker-only
  messages with `[sticker: name]` and polls with `[poll: question]`. Their
  content used to be empty, so `search` never found them.
- Bot cards are archived and printed with their text: the text, headings and
  descriptions of a Components V2 message, `[button: label]`,
  `[select: placeholder]`, `[option: label]` and a file's
  `[attachment: name]`, and an embed's author, description, fields and
  footer after its `[embed: title]` line. Components used to be ignored, so
  a card showed as an empty message, and an embed kept only its title.
  `dc tail` prints this text for live and edited messages too. A message
  already in the archive keeps its old content unless `dc tail` sees a later
  edit of it. To store a channel again, `purge` it and run `dc history`; that
  loses the archived copy of messages since deleted on Discord, so `export`
  the channel first.
- `recent`, `search`, `dc pins`, `dc search` and the `dc tail` snapshot print
  the whole message. They cut it at 300 characters, which hid the buttons of
  a card and the `[deleted]` mark of a long message.
- `dc tail` records the edit or deletion of a message with `[deleted]` inside
  its own text, such as a preview of a removed post. It took that text for
  the archive's own mark.
- The archive queries behind `recent`, `search`, `today`, `top`, `timeline`
  and `stats` fail when a stored row cannot be read. They used to leave the
  row out of the result without a word.
- `dc download` caps a long file name at 200 bytes. Multi-byte names were cut
  by characters and could still exceed the limit.
- `dc channels` leaves out channels hidden from the account (channel flag
  OBFUSCATED). They were listed under a placeholder name, with nothing in
  them the account could read.
- `dc send --help` says `--nonce` takes at most 25 characters, the limit the
  command enforces.

### Changed — CLI

- A declined confirmation prompt exits with status 3. It exited 0, as if the
  action had been carried out; 1 is still a failure and 2 a usage error.
  `export -o FILE` asks before overwriting an existing file unless the new
  `-y/--yes` is given, like the other prompts, and `purge` asks only when
  there are messages to delete.
- `dc friend unblock` refuses unless the user is blocked, and
  `dc friend accept` unless a friend request from the user is pending.
  Unblock used to remove a friendship of any kind and accept sent a new
  friend request, each reporting success. `dc friend remove` refuses a
  blocked user; it unblocked them.
- `dc account edit --username` sends the current password Discord requires
  for it, read from stdin with the new `--password-stdin`; without that flag
  the command stops before any request. It used to send no password, so the
  change failed and the `--bio`/`--pronouns` part of the same edit was never
  sent. When the account fields are saved and the profile update then fails,
  the error says so. `--password-stdin` refuses a terminal, where the
  password would show as it is typed: pipe it or redirect a file.
- `dc compose embed` adds an embed only when it shows something (a title,
  description, field, author, footer, image or thumbnail). `--content` alone,
  with or without `--file`, used to send an empty embed that Discord rejects,
  so nothing was posted. `--color`, `--url` or `--timestamp` without a visible
  field, and `--footer-icon`, `--author-url` or `--author-icon` without their
  parent flag, are refused instead of being sent or dropped.
- `dc snapshot` includes every channel (categories, voice, stage, forum and
  media too) and pages through all members. It held only text channels and
  the first 1,000 members, without marking the snapshot incomplete.
- `dc download` names each file `<attachment id>_<name>`, so an existing file
  is that attachment, already downloaded. Names used to come from a per-run
  counter (`image.png`, `image_1.png`, …), so a second channel's or a later
  run's files clashed with ones already there and were skipped without being
  counted; the summary said "Downloaded 0 files (0 errors)". Files kept under
  the old names are downloaded once more under the new ones. Skipped files
  are reported, and a file is written under a `.part` name first, so a failed
  write never looks finished.
- `dc invite delete`, `dc perms clear`, `dc account connection-remove`,
  `dc friend remove`, `dc friend block` and `dc dm-group remove` ask for
  confirmation unless `-y` is given, like every other destructive command.
  Scripts that run them need `-y`.
- `export --format yaml` writes YAML with serde-saphyr instead of
  serde_yaml, which is deprecated and archived upstream and is built on
  unsafe-libyaml, unmaintained per RustSec (RUSTSEC-2024-0449). IDs stay
  quoted strings; quoting style and line breaks can differ from before.
  Building the CLI needs Rust 1.89 or newer.

### Changed — library: breaking

- `MessageType`, `ChannelType` and `RelationshipType` gain an `Unknown(u8)`
  variant holding a value the crate does not name, and convert with
  `From<u8>` both ways. One unknown value used to fail the whole payload: a
  page of message history, a guild with its channels, or every relationship
  in READY. They are no longer fieldless, so `as u8` casts become
  `u8::from(..)`, and exhaustive matches need the new arm.
  `MessageType::StageRaiseHand` (30) is added.
- `GatewayIntents::default()` is every non-privileged intent. It was 16381,
  the user-client capabilities value, which as intents asked for the
  privileged `GUILD_PRESENCES` and for nothing from `DIRECT_MESSAGE_TYPING`
  up.
- `DiscordError::is_retryable()` is true only when resending is safe whatever
  the method: a 429, a connection that never opened, a gateway failure. It
  used to be true for a 5xx, a timeout and `DiscordError::Timeout`, after
  which Discord may already have carried the request out, so an embedder
  using `ResendPolicy::Never` and resending what it called retryable posted a
  message twice. The new `is_outcome_unknown()` covers those; resend them
  only for an idempotent method.
- `DiscordError::NotFound` gains `code` (Discord's JSON error code) and
  `message`, and `PermissionDenied` gains `code`. `NotFound` reads as
  `Unknown Message (message 2)`.
- `client::RatelimitingBucket::reset_at` is an `Instant` on the local
  monotonic clock, and `reset_after` is gone. `Ratelimit::pre_hook` returns
  `Result<()>`.
- `DiscordHttpClient::new` and `with_headers` panic when the proxy URL is not
  valid. They used to drop it and send every request directly.
  `DiscordUserBuilder::build` returns `DiscordError::InvalidRequest` instead.
- `post_multipart` and `post_raw_multipart` map a 400, 401, 403 or 404 to the
  same errors as a JSON request (`InvalidRequest`, `InvalidToken`,
  `PermissionDenied`, `NotFound`, ...) instead of `UnexpectedStatusCode`, and
  `post_raw_multipart` returns a 429 as `RateLimited`.
- `Gateway::send_raw`, `request_guild_members`, `request_soundboard_sounds`,
  `request_channel_info` and `send_voice_state_update` (and so
  `DiscordUser`'s voice calls) return `DiscordError::GatewayConnection` when
  no connection is open: before `connect()`, while the gateway waits to
  reconnect, after `disconnect()`. They used to return `Ok` and drop the
  payload. `update_presence` still keeps the presence for the next
  connection.
- `ScheduledEventOps::get_guild_scheduled_events` takes a `with_user_count`
  flag, which its docs described but it did not have, so `user_count` was
  never filled in. `Route::GetGuildScheduledEvents` gains the same field.
- `LobbyOps::bulk_update_lobby_members` returns the upserted
  `Vec<LobbyMember>` instead of a `Lobby`, and `Route::LobbyMembers`
  (`lobbies/{id}/members`, an endpoint Discord does not have) is replaced by
  `Route::BulkUpdateLobbyMembers`.
- `Route::GetGuildBans`, `GetPollAnswerVoters` and
  `GetGuildScheduledEventUsers` gain `after` and `limit` paging fields.
- `proto::StatusSettings::status_expires_at_ms` is field 4 (a `fixed64`), the
  status expiry in Discord's schema. It used to read and write field 5, which
  is when the status was set and is now `status_created_at_ms`
  (`with_status_created_at`). `CustomStatus::emoji_id` is a `fixed64` as in
  the schema; it was written as a varint, the wrong wire type, and a real
  emoji id decoded as `None`. `ThreadMember` (in `operations`) gains
  `member`.
- Edit request fields that Discord clears with JSON `null` are
  `Option<Option<T>>`: `None` leaves the value, `Some(None)` sends `null`.
  These are `EditGuildMemberRequest::channel_id` and
  `communication_disabled_until`, `EditProfileRequest::avatar`, `banner` and
  `accent_color`, `EditChannelRequest::parent_id` and `default_sort_order`,
  `EditGuildRequest::description`, `icon`, `banner`, `splash`,
  `afk_channel_id`, `system_channel_id`, `rules_channel_id` and
  `public_updates_channel_id`, `EditWebhookRequest::avatar`,
  `EditScheduledEventRequest::channel_id` and `description`,
  `EditVoiceStateRequest::request_to_speak_timestamp`, and
  `EditSoundboardSoundRequest::emoji_id` and `emoji_name`.
- `SlashCommandOps::edit_global_command` and `edit_guild_command` take the
  new `EditCommandRequest`, whose fields are all optional, instead of
  `CreateCommandRequest`.
- The ID types (`ChannelId`, `UserId`, ...) implement `TryFrom<u64>`
  instead of `From<u64>`, which panicked on 0, and `new_unchecked`, which
  turned 0 into 1, is gone. `new` still panics on 0.
- `Permissions` serializes as a decimal string, as Discord sends and expects
  it. `GatewayIntents`, `RoleFlags`, `ApplicationFlags`, `SkuFlags` and
  `LobbyMemberFlags` serialize as integers instead of flag-name text such as
  `"GUILDS | GUILD_MEMBERS"`. `Message` gains `message_reference`.
- `Component` gains `Button`, `StringSelect` and `TextInput` (Discord's
  component types 2 to 4) and `Unknown(Value)`, which keeps a type this crate
  does not know and sends it back unchanged; exhaustive matches need the new
  arms. A message's button row or string select failed to parse with
  "unsupported component type tag", as did any newer type, and a V2 `Label`
  could not wrap a text input nor a `Section` take a button accessory.
  `Component::Checkbox` loses `label` and `description`, which Discord's
  checkbox does not have (its text comes from a wrapping `Label`), so a real
  checkbox failed to parse; `Component::checkbox` takes only the `custom_id`.
- `CommandFramework::dispatch` takes the message's `guild_id` (`None` for a
  DM). `allow_dm(false)` was stored but never checked, so commands still ran
  in DMs; such a DM is now ignored, hooks included. Command names are matched
  as `case_insensitive` stands at dispatch time: one registered before
  `case_insensitive(false)` was stored lower-cased and then never matched its
  mixed-case name. Names that differ only in case are separate commands: the
  one typed exactly wins, and another spelling gets the first of them in byte
  order, not whichever the map listed first.
- `EmbeddedActivityUpdateV2Event` is the activity instance Discord sends:
  `application_id`, `instance_id`, `composite_instance_id`, `launch_id`,
  `location` (`EmbeddedActivityLocation`, whose `guild_id` is `None` in a
  private channel) and `participants` (`EmbeddedActivityParticipant`). It had
  the V1 layout, with top-level `guild_id`, `channel_id` and
  `embedded_activity`, so EMBEDDED_ACTIVITY_UPDATE_V2 never parsed.
  `EmbeddedActivity` is removed.
- The crate turns on only the tokio features the library uses (`macros`,
  `net`, `rt`, `sync`, `time`, and `tracing` for named tasks under
  `--cfg tokio_unstable`) instead of `full`; the `cli` feature adds
  `rt-multi-thread` and `signal`. A dependent that got another tokio feature
  through this crate (`rt-multi-thread` for `#[tokio::main]`, `signal`, `fs`,
  `io-util`, ...) must enable it in its own `tokio` dependency, as the README
  shows. bitflags' `serde` feature is no longer turned on either; no type of
  the crate used it.
- `GuildOps::bulk_ban` takes `reason: Option<&str>`, sent as the
  `X-Audit-Log-Reason` header Discord documents for the endpoint. A bulk
  ban could not be given an audit-log reason.
- `Component::UserSelect`, `RoleSelect`, `MentionableSelect` and
  `ChannelSelect` have `required` and `id`, `Component::FileUpload` has
  `file_types`, and `Component::CheckboxGroup` has `required`. A component
  received with them parsed, but lost them when it was serialized again.
- `TypedEvent` has the variants `InteractionSuccess` and
  `InteractionFailure`; a `match` on it without a wildcard arm needs them.
- `MessageUpdateEvent` has the public fields `sticker_items`, `poll`,
  `message_snapshots` and `components`, and `InteractionCreateEvent` has `nonce` (see "Fixed —
  library: user-account sessions"), so a struct literal of either must set
  them.
- A gateway connect attempt, the `GatewayHooks::token` answer and the
  WebSocket handshake together, gives up after 15 s;
  `Gateway::with_connect_timeout` sets the limit. Neither had one, so a hung
  handshake or credential source left the gateway in `Connecting` for good,
  with nothing to retry it. A `connect()` that runs out of time fails with
  `DiscordError::GatewayConnection` (and `connect_with_auto_reconnect`
  retries it); a reconnect counts it as a failed connect and tries again on
  the backoff ladder. A token hook that takes longer, such as a browser
  harvest, must raise the limit; `Duration::MAX` is taken as a year, in
  effect no limit. The client build-number fetch keeps its own 5 s limit and
  does not count.
- **A user token IDENTIFYs with no presence unless a status was chosen**, so
  the session takes the status saved in the account's settings. It always
  sent one, `online` by default, which overrode the saved status on every new
  session: in a recording, a client that sent none kept the account's saved
  `idle` in all 235 session entries. `Gateway::new` and
  `new_with_capabilities` take the status as `Option<UserStatus>`, as does
  `IdentifyDefaults::custom_status`; `DiscordUser::new` and
  `DiscordUserBuilder` default to `None`, and `with_status` / `status` set
  one. A status set at runtime (`set_status`, `set_activity`) still rides in
  every later IDENTIFY, and a bot token still IDENTIFYs as `online`. Pass
  `Some(UserStatus::Online)` (or call `with_status`) to keep the old
  behaviour. `DiscordUser::current_sessions` shows the status a session
  inherited (see "Added — library").
- `GatewayEvent` has the variant `Disconnected` (see "Added — library"); a
  `match` on it without a wildcard arm needs it. The `frames()` stream now
  carries one before `Stopped` when `disconnect()` closes a connection.
- `CompressionKind::Zstd` and the `zstd-stream` gateway URL are removed. The
  crate has no zstd decoder, so a gateway built with it dropped every frame,
  HELLO included, and never IDENTIFYd. Use `CompressionKind::Zlib` (see
  "Added — library") or `None`.
- `GatewayEvent` has the variant `SubscriptionDropped`, `TypedEvent` has
  `GuildMemberListUpdate` and `ThreadMemberListUpdate`, and `Opcode` has
  `LazyRequest` (14) and `GuildSubscriptionsBulk` (37) (see "Added —
  library"); a `match` on any of them without a wildcard arm needs the new
  arms. `Opcode::from` reads 14 and 37 as those, not as `Dispatch`, and the
  two member-list dispatches no longer arrive as `TypedEvent::Unknown`.
- The crate needs serde 1.0.181 or later.
- `TypedEvent` has the variant `UserGuildSettingsUpdate`; a `match` on it
  without a wildcard arm needs it. `ReadyEvent` has `presences`,
  `user_guild_settings` and `read_state`, `MessageUpdateEvent` has `message`,
  and `Message` has `channel_type` (see "Added — library"), so a struct
  literal of any of them must set them. `MessageUpdateEvent::deserialize`
  called as an inherent function reads the update's own fields and leaves
  `message` `None`; parse the event through `Deserialize`
  (`serde_json::from_value`, `TypedEvent::from_raw`) to get it.
- `Guild` has `threads`, `DispatchEvent` has `cached_message`,
  `MessageUpdateEvent` has `old_message` and `MessageDeleteEvent` has
  `message` (see "Added — library"), so a struct literal of any of them must
  set them; build a `DispatchEvent` with `DispatchEvent::new`.
- A READY drops every cached message and bumps the new `Cache::epoch`: a
  READY follows a new IDENTIFY, after which Discord replays nothing that
  happened while the session was down, so the cached messages could be
  stale or missing. A RESUME keeps them. READY also replaces the cached read
  states and presences.
- MESSAGE_UPDATE replaces a message the cache holds and no longer adds one
  it does not (see "Fixed — library").

### Changed — library: bot tokens

- A `Bot ` token IDENTIFYs with the documented bot payload: library
  `properties` and `intents` (every non-privileged intent unless set), with
  no capabilities, client fingerprint or build-number fetch. `init()` no
  longer fetches relationships for a bot token, which the endpoint rejects.

### Fixed — library: user-account sessions

The client IDENTIFYs with the web client's capabilities, which change the
shape of READY and guild payloads, while the cache and the ready logic
expected the bot shapes.

- `CACHE_READY` fires right after READY for a user session. It waited for one
  GUILD_CREATE per READY guild, which a user session never gets, so it never
  fired for an account in any guild. A bot with the GUILDS intent waits only
  for the guilds READY lists as unavailable, by id, so a guild joined later
  no longer counts; a GUILD_DELETE also settles one.
- READY's guilds, with their channels and roles, and its deduplicated `users`
  are cached; they were not, so a user session started with an empty cache.
  The guild fields a user session nests under `properties` are copied to the
  top level, and nested channels get their `guild_id`, before the cache,
  typed events and listeners see the payload; raw keys are kept. A READY
  drops cached guilds it no longer lists, and a guild payload drops cached
  channels and roles it no longer lists.
- GUILD_UPDATE merges into the cached guild instead of replacing it, which
  wiped its channels, `joined_at` and member count. A GUILD_DELETE for a
  guild the user left also removes its channels and roles; one for an outage
  keeps the guild. Channel and role events update the cached guild's lists.
  Each cached role records its guild, so a guild's roles are dropped this
  way, and by a READY or guild payload that no longer lists them, also after
  `time_to_live` evicted the guild itself.
- READY relationships get their `user` from READY's `users`, or from the list
  fetched at startup, instead of replacing that list with user-less entries.
  `Relationship::get_user_id` falls back to the relationship's `id`.
- `compute_permissions` applies @everyone and its overwrite when the channel
  has no `guild_id`, as channels nested in a guild payload do, finding it as
  the position-0 role; and it recognises a member that has only `user_id`.
- `get_full_guild_members` and `guild_members_iter` unwrap each
  members-search item from its supplemental wrapper. Every member used to
  parse empty, so the first page failed on its cursor. The cursor now sends
  `guild_joined_at` as Unix milliseconds in ascending join order, a page that
  does not parse is an error instead of an early, partial `Ok`, a cursor that
  does not advance is an error, and the 202 "index not yet available" reply
  is waited out a bounded number of times.
- MESSAGE_REACTION_ADD_MANY is a typed event,
  `TypedEvent::MessageReactionAddMany` (`MessageReactionAddManyEvent`), with
  `DiscordUser::on_reaction_add_many`. The default capabilities include
  DEBOUNCE_MESSAGE_REACTIONS, with which Discord batches reactions added to a
  message in quick succession into this event instead of one
  MESSAGE_REACTION_ADD each, so typed handlers missed exactly the busy
  moments: the event came through as `TypedEvent::Unknown`. An exhaustive
  `match` on `TypedEvent` needs the new arm.
- INTERACTION_CREATE parses for a user session, which gets only `id` and
  `nonce` for an interaction it created. `InteractionCreateEvent` gains
  `nonce`, and `application_id` and `interaction_type` are empty and 0 when
  absent. The event was always `TypedEvent::Unknown`, and
  `on_interaction_create` logged a deserialize warning instead of firing.
- GENERIC_PUSH_NOTIFICATION_SENT parses. Its payload sends every scalar as
  a string, `channel_type` `"1"` among them, and the message type under
  `message_type_`, so the event was always `TypedEvent::Unknown` (with a
  warning). `channel_type` and `message_type` read a string or an integer,
  and `message_type` reads either key.

### Fixed — library

- A request whose route path has a `.` or `..` segment is refused with
  `DiscordError::InvalidRequest` before anything is sent. Webhook and
  interaction tokens, invite codes and CLI arguments go into the path as
  given, and URL parsing resolves dot segments, so a crafted webhook URL such
  as `…/webhooks/1/x/../../../channels/2/messages` sent a request to another
  endpoint with the user's token.
- The `simd_json` feature now parses gateway frames with simd-json. It
  compiled the dependency but nothing called it. simd-json is built with
  run-time CPU detection, so the feature needs no AVX2 (the old docs said it
  did) and uses SIMD on a stock build; integers beyond `u64` read as floats,
  as with serde_json, instead of dropping the frame.
- The unused `secrecy` dependency of the `cli` feature is gone.
- The gateway and REST trust the same root certificates: the webpki
  (Mozilla) roots bundled in the binary. The gateway used the operating
  system's store while REST used the bundled roots, so in a container without
  CA certificates REST worked and every gateway connection failed its TLS
  handshake, and behind a TLS-intercepting proxy whose CA is installed in the
  OS only the gateway worked. A CA trusted only by the OS store is now
  refused by both.
- The doc examples compile and are checked by `cargo test --doc`. They were
  all marked `ignore`, and several no longer matched the API:
  `DiscordUserBuilder::cache_settings` called `DiscordUser::builder()`,
  `edit_message` built IDs with `ChannelId::new("123").unwrap()`, and
  `messages_iter` called `next()` on a stream that must be pinned first.
- Webhook and interaction tokens no longer reach logs or errors. Every
  non-2xx response logged its full URL at `warn`, a transport failure logged
  the raw `reqwest::Error` at `error`, and `DiscordError::Http`'s `Debug` and
  `source()` kept that error with its URL, so a failed webhook call printed
  the token (the CLI's default filter shows `warn`). URLs and route keys are
  now logged, and kept in `DiscordError::Http` and `RatelimitInfo::path`,
  with the token replaced by `:token`.
- `request_optional` logs a body that does not parse by its length, not its
  text, as the other request paths already did.
- The presence is kept across reconnects. `set_status`, `set_activity`,
  `set_custom_status`, `clear_activity` and `Gateway::send_presence` used to
  write op 3 straight to the socket: one sent before IDENTIFY made Discord
  close it (4003), one sent while reconnecting was dropped with `Ok`, and a
  new session went back to the configured status with no activity. The
  gateway now records the presence, every IDENTIFY carries it, and it is
  sent once the connection is live, again after a RESUME.
  `Gateway::update_presence` sets any op-3 presence the same way; it returns
  `NotInitialized` once the gateway has stopped and `InvalidRequest` for a
  value that is not a presence object.
- `content_safe` can no longer produce a ping from a display name. A name was
  substituted for `<@id>` after `@everyone`/`@here` were neutralized and
  without cleaning, so a nickname `everyone` turned `<@id>` into a live
  `@everyone`, and a name containing `<@456>` came out as a mention of user
  456. The result was not scanned again either, so a nickname `456` turned
  the message `<<@id>>` into `<@456>`, a live mention. A substituted name now
  starts with `@` and a zero-width space (`@\u{200B}Alice`, which reads as
  `@Alice`), its own `@` and `<` are broken the same way, and
  `@everyone`/`@here` are neutralized last, over the whole result.
- `TypedEvent::from_raw` logs a warning when a known event's payload does not
  parse. It still returns `TypedEvent::Unknown` with the payload, but the
  failure used to be silent, so a shape change dropped that event type with
  no trace.
- A rate-limit bucket left at zero is waited for by `X-RateLimit-Reset-After`
  on the monotonic clock. The wait used to be Discord's `X-RateLimit-Reset`
  epoch minus the local clock, so a clock 10 minutes slow added 10 minutes to
  every wait and a fast one never waited. A wait over 30 s is returned as
  `DiscordError::RateLimited` without sending, as a 429 that long already
  was: after a channel rename answered "retry after 600 s", the next PATCH to
  that channel used to hang for 10 minutes without an error.
- A 429 on `post_multipart` is handled like one on a JSON request: a wait
  over 30 s is returned as `RateLimited`, a global limit holds every route
  while it lasts, the rate-limit callback runs, and with the rate limiter
  disabled the 429 is returned. A file upload during a one-hour 429 used to
  sleep the hour and resend, up to five times.
- A `Retry-After` or `X-RateLimit-Reset*` header of `NaN`, `inf` or a huge
  number no longer panics the request, nor every later one on its route. A
  non-finite `Retry-After` reads as 5 s; a reset too far off is not recorded.
- The rate-limit bucket map drops buckets whose reset has passed whenever it
  records one, so it no longer keeps an entry for every route, emoji and
  interaction the client ever used. Webhook and interaction tokens in bucket
  keys are replaced by a hash, which keeps each token's own bucket (Discord
  limits a webhook per id and token, and every interaction follow-up shares
  the application's webhook id) without keeping the credential in memory.
- `post_multipart` has 30 s plus one second per 16 KiB of attachments, and
  `get_bytes` and `post_raw_multipart` have 10 minutes. All three shared the
  30 s limit of a JSON request, so a 10 MB file on a 2 Mbit/s uplink always
  failed, possibly after Discord had posted it.
- A 404 names the resource from Discord's JSON error code and the id that
  follows it in the route: `DELETE guilds/G/members/U/roles/R` answered
  "Unknown Role" is role R. It used to take the first resource in the URL and
  the last long number, so a missing message in a live channel read as
  "channel not found".
- A DELETE that is answered 404 after it was resent following a 5xx or a
  lost connection returns the `NotFound` inside a `DiscordError::Context`
  saying an earlier attempt may have carried it out, instead of a bare
  `NotFound` for a delete that may have worked.
- `DiscordUserBuilder::proxy` also carries the gateway's fetch of Discord's
  client build number, which went out directly, and an
  invalid proxy URL fails `build()` instead of being dropped, which sent
  every request directly. The gateway WebSocket still connects directly; the
  method's docs now say so.
- Calling `Gateway::connect()` on a running gateway, or `disconnect()` during
  a slow reconnect and then `connect()`, no longer lets the old supervisor
  close the new connection's socket and end its `frames()` stream. All
  supervisors shared one writer, so the old one closed the new socket on its
  way out, and the new IDENTIFY and heartbeats were dropped while "Sent
  identify payload" was logged. `connect()` and `disconnect()` now stop the
  running supervisor, close its socket and give the gateway fresh state; the
  old supervisor ends only the stream it was started with, and one still
  inside a slow `GatewayHooks::identify` cannot IDENTIFY on the closed
  socket, which would open a second session. A reconnect in progress also
  stops at once on `disconnect()` instead of finishing its connect first.
- A connection that ends is closed at once, with close code 4000 so the
  session stays resumable, instead of being kept open through the backoff
  (up to 60 s). `is_connected()` used to return `true` during that wait while
  `stage()` said `Disconnected`.
- `disconnect()` during a failed reconnect leaves the stage at
  `Disconnected`; the stopping supervisor used to write `Connecting` over it.
  A `connect()` that fails, and `connect_with_auto_reconnect` once it gives
  up, set the stage back to `Disconnected` and end the `frames()` stream with
  `Stopped` and the error. The stage used to stay at `Connecting` and the
  stream never ended, so a task waiting on it hung.
- The client build number is fetched by `Gateway::connect()` before the
  socket opens, with a 5 s limit, and only a fetched number is cached. It was
  fetched during the first IDENTIFY with no time limit, while the supervisor
  read no frames, sent no heartbeat and ignored `disconnect()`, and a failed
  fetch pinned the fallback number for the life of the process. A failed
  fetch now sends the fallback on that connection's IDENTIFYs, and the next
  `connect()`, or the next attempt of `connect_with_auto_reconnect` (which
  `DiscordUser::init` uses), tries again.
- `Gateway::new` and `DiscordUserBuilder::event_buffer_size` accept a buffer
  size of 0 as 1. `build()` accepted 0 and `init()` then panicked.
- `connect_with_auto_reconnect` waits 60 s between attempts from the 64th
  failure on. The backoff overflowed there: a panic in a debug build, no
  wait at all in a release build.
- A reconnect whose connect to READY's `resume_gateway_url` fails RESUMEs
  through the base URL next. It used to retry the resume host forever, which
  also kept a `with_url` proxy out of the path whenever direct access was
  blocked. `with_url`'s docs say that a RESUME goes to the resume host, so a
  proxy has to rewrite that field to stay in the path.
- Every IDENTIFY connects to `wss://gateway.discord.gg` and lets Discord
  place the session. The default URL was `gateway-us-east1-c.discord.gg`, one
  zone's resume host, so every new session landed on that zone. A RESUME
  still goes to READY's `resume_gateway_url`.
- A heartbeat not yet acknowledged when READY or RESUMED has not arrived no
  longer ends the connection. The first heartbeat is jittered, so it can go
  out right after HELLO, and a READY that took longer than one heartbeat
  interval to arrive (one recorded READY took 53 s) was cut off as a zombie
  at the next beat, wasting the IDENTIFY. Until READY or RESUMED, only the
  read timeout (two intervals without a frame) ends a connection.
- Docs: `GatewayHooks::token` says that `None` fails the first `connect()`,
  which `connect()` now documents with the rest of its errors; the hook said
  the supervisor would wait and ask again. The default close policy no
  longer claims that a session survives close codes 4000, 4001, 4002 and
  4005. It still RESUMEs after them, but the one RESUME recorded after a
  4002 was refused with op 9, after which the gateway IDENTIFYs.
- A `Gateway` whose `DispatchEvent` receiver was dropped, as a caller that
  reads only `frames()` does, logged a warning for every dispatch, thousands
  a day, and still built each event. Dispatches are skipped while nothing
  subscribes, with one warning per `connect()`. The `GatewayHooks` example
  drops the receiver (`let (gateway, _) = ...`); it bound it to
  `_dispatches`, which kept the newest events in memory, unread.
- Docs: `Gateway` and `GatewayHooks` say that a heartbeat request (op 1) is
  answered at once, with no hook to change it, and that the answer restarts
  the heartbeat schedule.
- A `GatewayEvent::Status` that does not fit a bounded `frames()` stream is
  sent again right after the `Lagged` report, or, when the report leaves no
  room for it, ahead of anything else as soon as there is. An unchanged
  status is not repeated, so the consumer used to keep the old one, for
  instance `Connecting` after a dropped `Live`, until the next change.
- Dropping the last listener for an event type hands that type back to
  `on_unhandled_event` listeners. It stayed marked as handled, so after one
  request/response or collector call (which subscribe to MESSAGE_CREATE
  briefly) MESSAGE_CREATE never reached an unhandled-event listener again.
- `GuildOps::ban_with_reason` and `begin_guild_prune` send the reason as the
  `X-Audit-Log-Reason` header, where Discord documents it. It went in the
  JSON body, which for a ban takes no `reason` (and for a prune only a
  deprecated one), so the audit-log entry could lack it.
- `GuildOps::get_bans` pages through every ban. It made one request, which
  Discord caps at 1000, so a larger guild got a truncated list.
- `GuildOps::bulk_ban` returns `DiscordError::InvalidRequest` for more than
  200 user ids, without sending anything. It banned the first 200 and dropped
  the rest without saying so.
- `LobbyOps::bulk_update_lobby_members` sends `POST
  lobbies/{id}/members/bulk`, the documented route, and refuses a list
  outside 1 to 25 entries before sending it. It sent `PATCH
  lobbies/{id}/members` and could never succeed; its docs promised
  full-roster replacement, which Discord does not do (members not listed are
  left alone). `unlink_channel_from_lobby` sends `PATCH
  lobbies/{id}/channel-linking` with no `channel_id`, as documented, instead
  of a `DELETE` Discord does not offer.
- `MessageOps::get_poll_answer_voters` and
  `ScheduledEventOps::get_guild_scheduled_event_users` page through every
  voter or subscriber. They stopped at Discord's first page (25 voters, 100
  subscribers) with no way to get the rest.
- `SoundboardOps::get_guild_soundboard_sounds` reads the sounds from the
  response's `items` object. It expected a bare array and failed on every
  answer.
- `StatusOps::set_custom_status` and `clear_custom_status` read the stored
  status settings first and keep them. They sent
  `show_current_game = false` on every call, turning off the user's "Share
  your detected activities" setting, and wrote the custom-status expiry into
  the status's creation time. Discord resets every status-settings field a
  change leaves out, so the stored ones are now carried over; the stored
  status expiry and creation time are dropped when the status itself
  changes. `clear_custom_status` keeps the stored status (online, idle, dnd
  or invisible) and its expiry, live and stored; it set the user online. The
  settings are read before the live presence changes, so a failed read
  changes nothing, and they are stored even when the gateway has stopped.
- `StatusOps::set_custom_status_with_emoji` returns
  `DiscordError::InvalidRequest` for an emoji with a `:` that is not
  `name:id[:animated]` with a numeric id. `"smile:"` used to send an emoji
  with id `""`.
- `ThreadOps::get_thread_member` and `list_thread_members` keep the guild
  member Discord embeds with `with_member`; `ThreadMember` had no field for
  it. `get_thread_members` pages like `list_all_thread_members`, and
  `list_all_thread_members` drops a page that does not move past the
  cursor: without `with_member`, API v10 does not page (per Discord's docs)
  and answers every call with all members, which the loop kept appending
  for a thread of 100 or more.
- Edit requests can clear a value. The docs said `None` cleared an avatar,
  a banner or a voice channel, but `None` left the field out, so Discord
  answered 200 and changed nothing: a channel could not leave its category
  and a guild could not drop its AFK or system channel.
  `EditGuildMemberRequest::disconnect_voice()` sent `"channel_id": ""`,
  which Discord rejects with 400, and the documented timeout-lifting values
  `""` and `"null"` are not timestamps. Both now send `null`, and
  `EditGuildMemberRequest::clear_timeout()` lifts a timeout.
- Editing an application command sends only the fields that are set. It
  always sent `name` and `description`, so a partial edit sent empty ones
  and got a 400, and options could not be removed.
- `Permissions` reads Discord's decimal strings as well as integers; it read
  only integers, so no role or overwrite field parsed. `RoleFlags`,
  `ApplicationFlags`, `SkuFlags`, `LobbyMemberFlags` and `GatewayIntents`
  read the integers Discord sends; they accepted only flag-name text.
- Bits this crate does not name are kept: `Message::flags` and
  `User::flags` dropped them on read and wrote the reduced value back, and
  `Attachment::flag_bits()` returned `None` when any was set, hiding
  `IS_SPOILER` beside a newer bit.
- `Message` keeps `message_reference`, the only link to the source of a
  forward, pin notice, crosspost or thread starter, and to a replied-to
  message that has been deleted. `Message::is_forward()` reads it.
- `Message::channel_id_typed`, `author_id`, `guild_id_typed`, `message_id`
  and `Member::user_id_typed` / `role_ids` return `None` (or skip the role)
  for an ID of `"0"` instead of panicking.
- `FormattedTimestamp` serializes its style (as the format letter, `"R"`),
  so a saved relative timestamp no longer comes back as `<t:unix>`.
  Values saved without a style still read.
- The auto-moderation `trigger_type` docs on `AutoModerationRule` and
  `AutoModerationRuleRequest` give Discord's numbers (1 KEYWORD, 3 SPAM,
  4 KEYWORD_PRESET, 5 MENTION_SPAM, 6 MEMBER_PROFILE). They listed 2 to 5,
  so a caller following them created the wrong rule type.
- `MessageBuilder::send` counts length limits in characters, as Discord
  does. It counted UTF-8 bytes, so about 700 characters of Vietnamese text,
  or an emoji-heavy embed title, were refused locally while `send_message`
  sent them. Content over 2000 characters returns
  `DiscordError::Model(ModelError::MessageTooLong)`, as `send_message` does.
- `MessageBuilder::send` returns `DiscordError::InvalidRequest` for a
  channel id that is not a snowflake (`<#123>`, ` 123`, `0`) without sending
  anything. It used to post to channel 1 and return Discord's 404.
- Collectors yield every matching event, in the order it was dispatched.
  Matches went into a 64-slot channel and were dropped once it was full, and
  each listener call ran on its own task, so two quick messages could come
  out swapped. A collector's listener now runs inside dispatch and its
  channel is unbounded: matches wait in memory until they are read.
- `ComponentInteractionCollector` yields only component interactions (type
  3: buttons and every select menu). It also let modal submissions (type 5)
  through, taking them for select menus.
- `compute_permissions` applies Discord's timeout and implicit rules. A
  timed-out member who is neither owner nor administrator keeps only
  `VIEW_CHANNEL` and `READ_MESSAGE_HISTORY`; without `VIEW_CHANNEL` no
  permission is left; outside threads, without `SEND_MESSAGES` the member
  also loses `SEND_TTS_MESSAGES`, `MENTION_EVERYONE`, `ATTACH_FILES` and
  `EMBED_LINKS`. It reported `SEND_MESSAGES` for a timed-out member, or one
  an overwrite hides the channel from, and Discord then answered 403.
  Permission bits newer than the crate are kept by `parse_perms` and through
  overwrite denials instead of being dropped.
- The cache drops a channel's messages with the channel: on CHANNEL_DELETE
  (a closed DM too), on THREAD_DELETE, when a fresh guild payload no longer
  lists the channel, and when the user leaves the guild, its threads
  included. Message rings were never removed, so one stayed for every
  channel ever seen.
- With `cache_guilds: false` the cache no longer stores guild channels and
  roles. They outlived the guild they belonged to, since a left guild's roles
  are found through the cached guild. DM channels are still cached.
- With `time_to_live` set, writes to the cache sweep out expired guilds and
  users at most once per TTL. They were evicted only when read, so a user
  nobody looked up again stayed forever.
- TTL eviction checks and removes an entry in one step. The value and its
  timestamp sat in two maps, so an update landing between the check and the
  removal was deleted, or kept without a timestamp and never expired.
- `VoiceChannelEffectSendEvent::sound_id` reads an ID sent as a bare
  integer, as Discord documents for default soundboard sounds; the whole
  event failed to parse.
- `Message::is_reply()` is true only for a message of type REPLY. It was
  also true for a thread starter message, which carries `referenced_message`
  as well. The `Message::as_reference` docs no longer say it can return
  `None`.
- A 429 with `X-RateLimit-Scope: shared` no longer counts toward the
  invalid-request budget (`invalid_request_count`). Discord does not count
  those toward the Cloudflare ban, so a burst of them could stop the client
  with `InvalidRequestThresholdReached` for nothing.
- The rate limiter takes one of a bucket's `remaining` slots for each
  request it lets go, so concurrent requests on one bucket wait for its
  reset once the slots the last answer reported are used. They all went out
  until one of them got a 429.
- `MessageOps::get_all_reactions` pages with the shared `after` walker: it
  stops when a page does not move past the highest user id. An endpoint
  that ignored `after` made it fetch the same full page forever.
- `MessageBuilder::send` refuses, with `ModelError::EmbedTooLarge`, embeds
  whose titles, descriptions, fields, footer texts and author names hold
  more than 6000 characters together, Discord's limit for one message. Only
  the per-field limits were checked, so Discord rejected it instead.
- `ReactionCollector` also yields the reactions batched in
  MESSAGE_REACTION_ADD_MANY, one item per user and emoji in the
  MESSAGE_REACTION_ADD shape. With the default capabilities Discord sends
  reactions added in quick succession that way, and the collector never
  saw them.
- `--no-default-features` builds no longer warn that
  `EventEmitter::on_event_inline` is unused; it is compiled with the
  `collector` feature, its only user.
- Docs: `GatewayHooks` says a slow `identify` stalls its connection's
  heartbeats; `StatusOps::set_custom_status` says it makes a GET and a PATCH
  on the settings-proto endpoint, and `set_custom_status_with_emoji` no
  longer claims the proto lacks the emoji; collectors say an unread one
  keeps every match in memory until dropped; `CacheSettings::cache_messages`
  says an archived thread keeps its messages; the `modal` module explains
  Label-based modals instead of calling them pending.
- `Cargo.toml` drops `homepage`, which repeated `repository`.
- The cache keeps threads, as channels: those READY and GUILD_CREATE list
  per guild (in the new `Guild::threads`), THREAD_CREATE and THREAD_UPDATE,
  THREAD_LIST_SYNC, which replaces the active threads of its parent channels
  (of the whole guild without `channel_ids`) and drops the ones it no longer
  lists with their messages, THREAD_MEMBER_UPDATE and THREAD_MEMBERS_UPDATE
  (the user's `member` entry and `member_count`). Threads were never cached,
  though in a recorded user session 69% of created and 86% of updated
  messages were in threads. Threads nested in a guild payload get the
  guild's id, as channels do. A user session misses most THREAD_DELETEs, so
  a MESSAGE_UPDATE that takes HAS_THREAD off a cached message also drops
  the message's thread, as Discord clears the flag when the thread is
  deleted; a thread whose message is not cached stays until a
  THREAD_LIST_SYNC of its parent or the next READY.
- A MESSAGE_UPDATE for a message the cache does not hold no longer goes in
  as the channel's newest message. In a recorded session, 157 updates of
  uncached messages, some days old, left 24 of 84 rings out of order, so
  `channel_messages` was no longer oldest first, and 5 of the 22 evictions
  they caused removed a newer message.
- Cached messages follow MESSAGE_REACTION_ADD, _ADD_MANY, _REMOVE,
  _REMOVE_ALL and _REMOVE_EMOJI: `count`, `count_details`, and `me` /
  `me_burst` for the user's own reactions, counted once when a RESUME
  replays one. They stayed at the reactions the message was cached with,
  which a gateway message never carries, though 98% of 2,232 recorded
  reaction events were for a cached message. A MESSAGE_UPDATE without
  `reactions` keeps the cached ones.
- Dispatching builds a listener's task name only under
  `--cfg tokio_unstable`, where tokio-console shows it, instead of once per
  listener and event. The cache and the READY handling parse payloads in
  place (`T::deserialize(&value)`) instead of cloning each one first.

### Added — library

- `GatewayEvent::Disconnected { kind, code, reason }` on the `frames()`
  stream, sent when a connection ends, before the wait for the next connect,
  and when a reconnect attempt fails. `DisconnectKind` says why:
  `CloseFrame` (with its code and reason), `StreamError` (with the error),
  `StreamEnded`, `ReconnectRequest` (op 7), `InvalidSession { resumable }`
  (op 9), `Zombie` (a heartbeat not acknowledged), `ReadTimeout`,
  `ConnectFailed` or `Shutdown`. A socket that failed or ended without a
  close frame, a zombie and a read timeout used to look alike, as a
  reconnect with `ReconnectCause::Failure` seen only in the log. The event
  holds no URL and no token. The `Connecting` status of the reconnect that
  follows carries the `ReconnectCause` as its detail (`Resume`, `Identify`
  or `Failure`), so after a close frame the close policy's verdict is
  visible too.
- `Gateway::heartbeat_requests` counts the heartbeat requests (op 1)
  Discord sent since `connect()`, and `Gateway::last_ack_age` is the time
  since the last heartbeat ACK, beside `latency()`. In a recording, 28 of 34
  closes with code 1000 came within 30 s of a heartbeat request, with the
  last ACK 55 s to 12 min old.
- `Gateway::session_snapshot` returns the session a RESUME would take over,
  as a `SessionSnapshot` (`session_id`, `seq`, `resume_url`), and
  `Gateway::with_session` gives one to the next `connect()`, which RESUMEs it
  instead of IDENTIFYing. A process that stores the snapshot before it stops
  keeps its session across a restart while Discord still holds it; a refused
  RESUME falls back to IDENTIFY. `SessionSnapshot`'s `Debug` prints the
  session id as `<redacted>`, and the debug log line on READY no longer
  prints it either.
- `DiscordUserBuilder::super_properties` and `timezone` send
  `X-Super-Properties` and `X-Discord-Timezone` with every REST request of a
  user token. `DiscordHttpClient`'s setters for them take `&mut self`, which
  a `DiscordUser` never exposes, so they could not be set, while the docs
  said every request carried them.
- `Component::from` turns a `CreateButton` into a `Component::Button` and a
  `CreateSelectMenu` into a `Component::StringSelect`, for a `Section`
  accessory or a `Component::ActionRow`. `CreateSelectMenuOption` implements
  `Deserialize` and `PartialEq`.
- `InteractionSuccessEvent` and `InteractionFailureEvent`, with
  `DiscordUser::on_interaction_success` and `on_interaction_failure`: a user
  session learns whether an interaction it created succeeded, and why not.
- `typed_events` has fixture tests for READY and GUILD_CREATE as a user
  session gets them, MESSAGE_CREATE and MESSAGE_UPDATE, reactions,
  interactions, voice channel effects and embedded activities, each checked
  to parse into its own variant rather than `TypedEvent::Unknown`.
- `CompressionKind::Zlib` works: it negotiates `compress=zlib-stream`, on the
  RESUME host too, and each connection inflates the stream with a context of
  its own, holding binary frames back until a message ends at a sync flush.
  It used to connect uncompressed, and a `zlib-stream` asked for through
  `with_url` was inflated frame by frame, which corrupts or rejects every
  message that refers back to an earlier one. On a recorded user session it
  cuts inbound gateway traffic about sevenfold (16.7 MB a day to 2.2 MB).
  The default stays `CompressionKind::None`. IDENTIFY still sends
  `"compress": false`, the separate per-payload flag. A stream that fails to
  inflate ends the connection with `DisconnectKind::StreamError`.
- Guild subscriptions for user sessions: `Gateway::subscribe_guild` sends op
  37 and `Gateway::request_lazy_guild` sends op 14, for one guild, as a
  `GuildSubscription` (typing, threads, activities, `member_updates`,
  member-list ranges per channel and thread member lists). The op-14 frame
  and op 37's `typing`, `threads` and `activities` copy what Discord accepted
  from a recorded client; op 37's other fields, sent only when set, use the
  web client's names and were not seen live. Both refuse, with
  `DiscordError::InvalidRequest`, what Discord answers by closing the
  connection with 4002: more than 5 channels, or ranges that are not
  ascending, not disjoint or wider than 100. A user session gets no guild
  typing, member sidebar or thread member lists without them, and
  `send_raw` was the only way to send them. The gateway keeps the latest
  subscription per guild and opcode, sends it again after every READY (a
  new session holds none) but not after RESUMED, and sends one asked for
  while the connection was not live once it is; the call returns
  `DiscordError::GatewayConnection` when the frame was not written to a
  live connection. `Gateway::remove_guild_subscription` forgets a guild's.
- A 4002 close names no frame, so subscriptions go out one at a time, 1.5 s
  apart and 1.5 s after any other frame of the caller's (presence,
  `send_raw`, voice state, member requests), as the recorded client paces
  them; `subscribe_guild` and `request_lazy_guild` wait their turn. When a
  connection closes with 4002 within 1.5 s of a subscription, with no frame
  of the caller's written after it, the gateway drops that subscription and
  reports `GatewayEvent::SubscriptionDropped { guild_id, op }` on the
  `frames()` stream, right after the `Disconnected` event, so a rejected
  subscription is not sent again after every READY into the same close. A
  later 4002, or one after a frame of the caller's, drops nothing.
- `GuildMemberListUpdateEvent` (GUILD_MEMBER_LIST_UPDATE, the member
  sidebar: 17.8% of the dispatches in a recorded user session) and
  `ThreadMemberListUpdateEvent` (THREAD_MEMBER_LIST_UPDATE), with
  `DiscordUser::on_guild_member_list_update` and
  `on_thread_member_list_update`. A page's `ops` are `MemberListOp`s
  (`Sync`, `Insert`, `Update`, `Delete`, `Invalidate`) over
  `MemberListItem`s (a `Group` heading or a `Member` with its presence); an
  op or item the crate does not model, or one that does not parse, is kept
  as `Unknown` with its JSON instead of failing the page. All 3,866 complete
  pages and the 4 thread lists of the recording parse.
- `MessageUpdateEvent::message` holds the whole edited message. All 8,419
  MESSAGE_UPDATEs of a recorded user session were whole messages, of which
  the typed event kept eight fields and dropped the type, flags, components,
  thread, reference, mentions and member. An update that is not a whole
  message, such as an embed added to a link, still parses, with `message`
  `None`. The cache now parses each MESSAGE_CREATE and MESSAGE_UPDATE once,
  taking the author from the message instead of parsing it again, and a
  typed MESSAGE_UPDATE that is a whole message fills its other fields from
  that one parse. Each typed listener and the cache still parse an update
  separately.
- `ReadyEvent::presences` holds the friends' statuses READY carries (11 to
  17 per READY in a recorded session; in 18 of its 29 sessions the guildless
  PRESENCE_UPDATEs that followed never covered half of them), as
  `PresenceUpdateEvent`s without `guild_id`. A READY carries them for
  IDENTIFY capabilities 0; the default capabilities move them to
  READY_SUPPLEMENTAL's `merged_presences`. `ReadyEvent::user_guild_settings`
  holds the per-guild notification settings as received, and
  `TypedEvent::UserGuildSettingsUpdate` carries their changes as received;
  that event used to be `TypedEvent::Unknown`. `ReadyEvent::read_state` is a
  `ReadState` (`version`, `partial`, and `ReadStateEntry`s with `id`,
  `read_state_type`, `last_message_id` and `mention_count`), read from the
  versioned object the default capabilities ask for or from the plain array
  sent without them. A `read_state` that does not parse is logged and left
  `None` instead of failing READY. A presence or read-state entry that does
  not parse (a presence keyed by `user_id`, an entry with no `id`) is left
  out with a warning, so one such entry costs neither READY nor the other
  entries, and a `last_message_id` sent as `0` reads as `None`.
- `Message::channel_type` (gateway messages carry it; in the recording 69% of
  created and 86% of updated messages were in threads) and
  `Message::thread_id()`, the thread a message announces or starts: a type 18
  notice's `message_reference.channel_id` (its own id is not always the
  thread's), a type 21 starter's `channel_id`, or the `thread` of the message
  a thread was started from. `is_reply()` still goes by the type, since
  thread notices, pins, crossposts and forwards carry `message_reference`
  too; its docs point to `message_reference` for a reply's target.
- `DiscordUser::on_typed_event_ordered` registers a typed handler that runs
  inside the dispatch, in gateway order, as the collectors' listeners do.
  The `on_*` handlers each run on their own task, so two events on one
  message that arrive milliseconds apart (in a recording, 44 create-then-edit
  and 273 edit-then-edit pairs within 5 ms) could reach them in either order.
  An ordered handler holds up later events while it runs, so it must return
  at once. A panic in one is caught and logged, so it does not end the task
  that updates the cache and runs every handler.
- `SlashCommandOps::invoke_application_command` runs a slash command as the
  user, as the Discord client does: `POST /interactions` with a type 2 body
  carrying the application, guild, channel, the gateway session's id
  (`Gateway::session_snapshot`), the caller's `data` and a fresh snowflake
  nonce. It resolves to the INTERACTION_SUCCESS (`Ok`) or INTERACTION_FAILURE
  (`Err`, with its `reason_code`) carrying that nonce, whether that arrives
  before or after INTERACTION_CREATE or the POST's answer, and fails with
  `DiscordError::Timeout` when neither arrives in time.
- `DispatchEvent::cached_message` holds the message the cache replaced or
  removed before listeners ran: the version a MESSAGE_UPDATE replaced, or
  the message a MESSAGE_DELETE deleted. Typed handlers get it as
  `MessageUpdateEvent::old_message` and `MessageDeleteEvent::message`. It is
  an `Arc`, so listeners that ignore it cost no copy. In a recording, 221 of
  278 deletes and 8,244 of 8,419 updates were for a cached message, which
  was gone before any listener could see it.
- `Cache::epoch` counts the READYs the cache applied, so a consumer can tell
  a new session, which replays nothing it missed, from a RESUME; the
  `cache` module docs explain the difference.
- `Cache::read_state(channel_id)` gives where the user has read up to and
  the unread mentions, from READY's `read_state` (a READY replaces them) and
  MESSAGE_ACK, a read in any of the user's clients. An ack older than the
  last one applied to the channel, by its `version`, is ignored.
- `Cache::presence(user_id)` gives the last presence received for a user,
  from READY's `presences`, READY_SUPPLEMENTAL's `merged_presences.friends`
  (where the default capabilities send the friends' presences, each read on
  its own and skipped when it does not parse) and PRESENCE_UPDATE; a READY
  replaces them. `CacheSettings::time_to_live` evicts presences as it does
  users.
- `Channel::is_thread()`.
- `DiscordUser::current_sessions` returns the account's sessions on every
  device, with their statuses, from READY's `sessions` and the latest
  SESSIONS_REPLACE. A user session that IDENTIFYs without a status takes the
  account's saved one, and these say which it took.
- `DiscordUser::with_gateway_config` and `DiscordUserBuilder::gateway_config`
  configure the `Gateway` that `init()` builds, before it connects, so a
  `DiscordUser` can RESUME a stored session (`Gateway::with_session`),
  enable `zlib-stream` (`Gateway::with_compression`), change the connect
  timeout or install hooks. `init()` built the gateway itself, so these
  were out of reach.

## 0.7.0

The gateway can now run as the socket layer of another program: a sans-IO
core, caller hooks for policy, and an ordered stream of raw frames. Several
reconnect defaults change with it; they are listed first because they alter
observable timing for every current user. Plan and findings:
`docs/plans/2026-10-06-gateway-transport.md`.

The REST client stops sending a request twice when the first attempt may
already have been carried out, and its credential can be replaced while it is
in use. Both were found auditing the crate as the transport of a dashboard
that posts as a user account: a POST that timed out could become several
messages, and a rotated token meant a new client and lost rate-limit state.

### Changed — library: reconnect timing

- **HELLO is answered at once.** IDENTIFY or RESUME used to follow a fixed
  500 ms pause, which also blocked the read loop.
- **An unacknowledged heartbeat ends the connection at the next heartbeat
  tick.** The zombie check never fired before, so a dead socket lasted until
  the read timeout of two heartbeat intervals (about 82 s).
- **Op 9 reconnects instead of waiting on the reader.** A resumable op 9 now
  reconnects and RESUMEs (250 ms when the backoff is at its floor). A
  non-resumable one drops the session and reconnects with IDENTIFY after a
  jittered 1–5 s, or the backoff if longer. Previously both waited 1–5 s
  inside the read loop and answered on the same socket.
- **Every reconnect goes through one backoff ladder (1 s doubling to 60 s).**
  The fixed 500 ms pause between connections is gone. A close that keeps the
  session RESUMEs after 250 ms while the ladder is at its floor; a socket
  error, a missed heartbeat ACK, a read timeout, a refused connect or close
  4008 waits the ladder; a
  session-ending close waits the IDENTIFY window above. The ladder advances
  on every reconnect and resets only at the first heartbeat ACK after READY
  or RESUMED — not at READY itself — so a connection that reaches READY and
  is then closed keeps slowing down instead of re-IDENTIFYing every 500 ms.
  The pure planner is public as `gateway::plan_reconnect`.

### Changed — library: when a REST request is sent again

- **A POST or a PATCH is never sent again after a 5xx or a transport failure.**
  It used to be re-sent up to five times on a 5xx, a timeout or a reset
  connection. Discord may already have carried out the first attempt, and
  `send_message` carries no nonce, so one call could post up to five
  messages. GET, HEAD, OPTIONS, PUT and DELETE are still re-sent there.
  A 429 is still waited out and re-sent for every method: Discord carried
  nothing out.
- **`post_multipart` is never re-sent after a transport failure**, for the
  same reason. It is still re-sent after a 429.
- The policy is `client::ResendPolicy`: `IdempotentOnly` (the default,
  described above) or `Never`, which re-sends nothing and returns a 429 as
  `DiscordError::RateLimited`, the bucket still recorded so the next request
  waits for its reset. Set it with `DiscordHttpClient::with_resend_policy` or
  `DiscordUserBuilder::resend_policy`.

### Changed — library: breaking

- `DiscordHttpClient::token()` returns `String` instead of `&str`, because the
  token can now be replaced while the client is shared.

### Fixed — library

- RESUME now targets READY's `resume_gateway_url` (with the base URL's query
  appended) instead of the base gateway URL, which invited an op 9 and turned
  a free RESUME into an IDENTIFY. A fresh IDENTIFY still uses the base URL.
- After a fatal close, `Gateway::is_connected()` returned `true` because the
  writer outlived the supervisor. The writer is now cleared.
- RESUME strips a `Bot ` / `Bearer ` prefix from the token, as IDENTIFY
  already did.
- A heartbeat request from Discord (op 1) is answered at once. It used to be
  ignored until the next scheduled heartbeat. The schedule restarts from the
  requested beat.
- The synthetic `CACHE_READY` dispatch now follows the event that completes
  the cache (READY with no guilds, or the last `GUILD_CREATE`). It used to be
  sent just before that event, so a subscriber heard "ready" before the last
  guild it covered.
- Crates that depend on this one no longer fail to build with E0433 in
  `events.rs`. Named listener tasks (`tokio::task::Builder`) are now used
  only under `--cfg tokio_unstable`; without it, listeners are spawned with
  `tokio::spawn`. CI checks a dependent crate built outside the repository.
- A PUT, POST or PATCH answered 204 with an empty body no longer returns
  `DiscordError::Json` through `put::<()>` and its siblings. Pinning a
  message, adding a reaction and joining or adding to a thread all failed
  this way after Discord had carried them out. An empty body now reads as
  JSON `null`, which `()` and `Option<_>` accept.
- A configured `content-type` header is no longer sent beside a multipart
  request's own `multipart/form-data; boundary=…`, which made two.
- A response body that fails to parse is logged by its length, not its text.

### Added — library

- `GatewayHooks`, installed with `Gateway::with_hooks`: `token` (asked before
  every connect; a changed token drops the session), `invalidate` (on 4004),
  `identify` (the whole IDENTIFY body), `on_close` (returns a `CloseVerdict`:
  `Resume`, `Identify`, `Retry` or `Stop`) and `delay` (reconnect pacing).
  Every method defaults to the library's behaviour (`DefaultHooks`,
  `default_close_verdict`, `plan_reconnect`, `IdentifyDefaults`).
- `Gateway::frames(FrameBuffer)`: one ordered stream of every inbound frame
  (raw text, opcode, Discord's `s` and `t`) and every status change
  (`Connecting`, `Live`, `AuthFailed`, `Stopped`). The reader never waits on
  it; a bounded stream reports what it dropped as `Lagged`. The existing
  `DispatchEvent` broadcast is unchanged.
- `Gateway::with_url` (base URL override, for tests and proxies),
  `Gateway::with_client_build_number` (pin the IDENTIFY build number instead
  of fetching it), `Gateway::identify_defaults`.
- `DiscordHttpClient::set_token` and `replace_headers` replace the credential
  for every later request on the client and all its clones, keeping the
  rate-limit buckets. `replace_headers` takes the token from the
  `authorization` entry, as `with_headers` does, and refuses a map without
  one.
- `DiscordHttpClient::with_api_base` sends relative routes somewhere other
  than `client::API_BASE` (now public): a stand-in server in a test, or a
  recording proxy.
- `tests/rest_loopback.rs` drives the client against a scripted HTTP server
  on 127.0.0.1 and counts how many times each call was sent.

### Known limitations

- Compressed transports do not work. `CompressionKind::Zlib` negotiates
  nothing, and a `zlib-stream` requested through `with_url` is not decoded
  reliably: depending on the `flate2` version, a frame is rejected or, once it
  refers back to earlier frames, decodes to corrupted text.
  `CompressionKind::Zstd` cannot decode any frame. Both are now documented on
  `CompressionKind`, and a test pins the `zlib-stream` behaviour.

### Fixed — CLI (`discord` binary)

- `discord download` now treats `\` as a path separator on every platform
  when it derives a local file name. On Linux and macOS an attachment named
  `..\evil.exe` was saved under that literal name, backslash included: inside
  the download directory, but a traversal for anything that later reads the
  directory from Windows. It is now saved as `evil.exe`.

### Changed — CLI (`discord` binary)

- **The local archive is now per-user, not per-directory.** With no `--db`, the
  SQLite path resolves to `$DISCORD_DB`, else `~/.discord/discord.db`
  (`%USERPROFILE%\.discord\discord.db` on Windows; `./discord.db` only when no
  home directory can be determined). The parent directory is created on first
  open. `DISCORD_DB` is read from the process environment only — it is resolved
  before `.env` is loaded, so a `DISCORD_DB=` line there has no effect.

  Previously the default was `./discord.db`, relative to the working directory,
  so a `cd` silently switched to a different — usually empty — archive, and
  `sync`/`search` appeared to lose data. An archive written by an earlier
  version is not migrated: move the file to `~/.discord/discord.db`, or point
  `$DISCORD_DB` at it. To make that transition visible rather than silent, the
  CLI now warns on stderr when it starts in a directory holding a `./discord.db`
  it is not using.

- **A leading `~` is expanded in `--db` and `$DISCORD_DB`.** A shell expands it
  before the value arrives, but a quoted flag, a `.env` line, or a systemd unit
  does not — and since missing parents are created, an unexpanded `~/a.db`
  produced a directory literally named `~` in the working directory. `~user` is
  left untouched, as resolving it needs a passwd lookup.

- **A directory or archive the CLI creates is owner-only** (`0700` / `0600` on
  Unix), matching the treatment of `.env`: the archive stores message bodies.
  The file is pre-created before SQLite opens it, so the derived `-wal` and
  `-shm` siblings inherit the same mode. Pre-existing paths are left alone —
  their permissions may have been widened deliberately.

## 0.6.1

### Fixed — library

- `send_files` and the `MessageBuilder` send path added the user-account
  `mobile_network_type` fingerprint unconditionally, leaking it under
  application (bot) tokens; Discord rejects those requests with `403` code
  `40333`. Both now gate on the token type, matching `send_message` /
  `reply_to_message`.

### Changed — CLI

- The write layer unified on the canonical `is_application_token()` helper
  (was a divergent `is_app_token()` with inconsistent call sites).

## 0.6.0

CLI client-parity pass — closes many gaps against the official Discord client.
Library API is backward compatible except for one additive trait method.

### Added — library

- `StatusOps::set_custom_status_with_emoji` — set a live custom status with a
  unicode or custom (`name:id`) emoji over the gateway.

### Added — CLI (`discord` binary)

- **Bulk ban**: `dc ban bulk <guild> <id,id,…>` (up to 200 users).
- **Member prune**: `dc member prune-count` and `dc member prune`.
- **Member search**: `dc member search <guild> <query>`.
- **Audit-log filters**: `dc audit … --user --action-type --before --after`.
- **Send options**: `dc send … --tts --silent --suppress-embeds --no-mentions --nonce`.
- **Rich embeds**: `dc compose embed` now supports `--footer(-icon)`,
  `--author(-url/-icon)`, `--image`, `--thumbnail`, `--timestamp`, and
  repeatable `--field "name|value|inline"`.
- **Thread types**: `dc thread create --type public|private|announcement`.
- **Forum posts**: `dc thread forum-post <chan> <name> <message> --tag <id>`.
- **Remote search filters**: `dc search … --author --mentions --has --pinned
  --before --after` (keyword now optional).
- **Presence**: `competing` activity type, and `--emoji` for custom status.
- **Notification settings**: `dc notify guild` / `dc notify channel`
  (mute, level, suppress @everyone/roles, per-channel overrides).
- **Read-state**: `dc notify read-channel` / `dc notify read-guild`.
- **User notes**: `dc account note-get` / `note-set`.
- **DM listing**: `dc dms`.
- **Friend nickname**: `dc friend nickname <user> <nick>`.
- **Account**: `dc account edit --global-name`; connections management
  (`dc account connections` / `connection-edit` / `connection-remove`).

## 0.5.0

Full Discord client CLI: attachments, presence, group DMs, automod, soundboard,
stage, application commands, and 15 nested command groups.
