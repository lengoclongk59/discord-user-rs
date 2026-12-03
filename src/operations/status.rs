//! Status operations for DiscordUser

use serde::Deserialize;
use serde_json::{json, Value};

use crate::{
    context::DiscordContext,
    error::{DiscordError, Result},
    proto::{CustomStatus, PreloadedUserSettings, StatusSettings},
    route::Route,
    types::*,
};

/// Parsed response from a `PATCH /users/@me/settings-proto/{type}` call.
///
/// Mirrors the body Discord's web client consumes: the server echoes the full
/// authoritative `PreloadedUserSettings` proto plus an `out_of_date` flag set
/// when the supplied `required_data_version` was stale and the patch was
/// rejected (the local edit is silently dropped — the returned `settings` are
/// the canonical state).
#[derive(Debug, Clone)]
pub struct SettingsProtoResponse {
    /// True iff the server discarded the local edit because the
    /// `required_data_version` we sent did not match the server's version. The
    /// returned `settings` reflect the server's authoritative state.
    pub out_of_date: bool,
    /// Decoded `PreloadedUserSettings` proto. Only the `status` sub-message is
    /// materialized; every other top-level field is intentionally skipped.
    pub settings: PreloadedUserSettings,
    /// The raw base64 settings string returned by Discord. Useful for cache
    /// round-tripping and for follow-up PATCHes that need to preserve fields
    /// our decoder ignores.
    pub raw_settings_b64: String,
}

#[derive(Deserialize)]
struct RawSettingsProtoResponse {
    settings: String,
    #[serde(default)]
    out_of_date: bool,
}

/// Rich presence activity sent via the gateway Presence Update opcode (op 3).
///
/// Maps to the Discord activity `type` integers:
/// 0 = Playing, 1 = Streaming, 2 = Listening, 3 = Watching, 5 = Competing.
///
/// # Example
/// ```no_run
/// use discord_user::operations::{ActivityData, StatusOps};
/// use discord_user::UserStatus;
///
/// # async fn example(user: &discord_user::DiscordUser) -> discord_user::Result<()> {
/// user.set_activity(ActivityData::playing("Chess"), UserStatus::Online).await?;
/// user.set_activity(ActivityData::streaming("Coding", "https://twitch.tv/me"), UserStatus::Online).await?;
/// # Ok(())
/// # }
/// ```
#[derive(Debug, Clone)]
pub enum ActivityData {
    /// "Playing {name}" — type 0
    Playing { name: String },
    /// "Streaming {name}" — type 1; requires a Twitch/YouTube URL
    Streaming { name: String, url: String },
    /// "Listening to {name}" — type 2
    Listening { name: String },
    /// "Watching {name}" — type 3
    Watching { name: String },
    /// "Competing in {name}" — type 5
    Competing { name: String },
}

impl ActivityData {
    pub fn playing(name: impl Into<String>) -> Self {
        Self::Playing { name: name.into() }
    }
    pub fn streaming(name: impl Into<String>, url: impl Into<String>) -> Self {
        Self::Streaming {
            name: name.into(),
            url: url.into(),
        }
    }
    pub fn listening(name: impl Into<String>) -> Self {
        Self::Listening { name: name.into() }
    }
    pub fn watching(name: impl Into<String>) -> Self {
        Self::Watching { name: name.into() }
    }
    pub fn competing(name: impl Into<String>) -> Self {
        Self::Competing { name: name.into() }
    }

    fn to_json(&self) -> Value {
        match self {
            Self::Playing { name } => json!({ "name": name, "type": 0 }),
            Self::Streaming { name, url } => json!({ "name": name, "type": 1, "url": url }),
            Self::Listening { name } => json!({ "name": name, "type": 2 }),
            Self::Watching { name } => json!({ "name": name, "type": 3 }),
            Self::Competing { name } => json!({ "name": name, "type": 5 }),
        }
    }
}

/// Decodes a base64 `settings` string from the settings-proto endpoint.
fn decode_settings(b64: &str) -> Result<PreloadedUserSettings> {
    PreloadedUserSettings::from_base64(b64)
        .map_err(|e| DiscordError::Other(format!("failed to decode settings-proto response: {e}")))
}

/// The status settings to PATCH. Discord resets every field of the message
/// that the PATCH leaves out, so the stored ones are carried over; the stored
/// status expiry and creation time belong to the stored status and are
/// dropped when it changes.
fn next_status_settings(
    stored: Option<StatusSettings>,
    status: &str,
    custom_status: Option<CustomStatus>,
) -> StatusSettings {
    let mut next = stored.unwrap_or_else(|| StatusSettings::new(""));
    if next.status != status {
        next.status = status.to_string();
        next.status_expires_at_ms = None;
        next.status_created_at_ms = None;
    }
    next.custom_status = custom_status;
    next
}

/// The activity `emoji` object for `emoji`: `name:id[:animated]` is a custom
/// emoji, anything without a `:` a unicode emoji carried in `name`.
fn activity_emoji(emoji: &str) -> Result<Value> {
    if !emoji.contains(':') {
        return Ok(json!({ "name": emoji }));
    }
    let mut parts = emoji.split(':');
    let name = parts.next().unwrap_or_default();
    let id = parts.next().and_then(|id| id.parse::<u64>().ok());
    let animated = parts.next();
    match (name, id, parts.next()) {
        (name, Some(id), None) if !name.is_empty() => {
            let animated = animated.is_some_and(|a| a == "1" || a.eq_ignore_ascii_case("true"));
            Ok(json!({ "name": name, "id": id.to_string(), "animated": animated }))
        }
        _ => Err(DiscordError::InvalidRequest(format!(
            "custom emoji must be name:id[:animated] with a numeric id, got {emoji:?}"
        ))),
    }
}

/// Sets the live presence and stores the status settings, with
/// `custom_status_text` as the custom status. A `status` of `None` keeps the
/// stored one.
async fn write_custom_status<C: DiscordContext + ?Sized>(
    context: &C,
    status: Option<UserStatus>,
    custom_status_text: Option<&str>,
    expires_at_ms: Option<u64>,
) -> Result<SettingsProtoResponse> {
    let stored: RawSettingsProtoResponse = context
        .http()
        .get(Route::SettingsProto { version: 1 })
        .await?;
    let stored = decode_settings(&stored.settings)?.status;
    let status = match status {
        Some(status) => status.as_str().to_string(),
        // Never set: online, the default.
        None => stored
            .as_ref()
            .map(|s| s.status.clone())
            .filter(|status| !status.is_empty())
            .unwrap_or_else(|| UserStatus::Online.as_str().to_string()),
    };

    // Build WebSocket presence payload
    let mut activities = Vec::new();
    if let Some(text) = custom_status_text {
        if !text.is_empty() {
            let mut activity = json!({
                "name": "Custom Status",
                "type": 4,
                "state": text,
                "emoji": null
            });
            if let Some(expires) = expires_at_ms {
                activity["timestamps"] = json!({ "end": expires });
            }
            activities.push(activity);
        }
    }

    let presence = json!({
        "status": status,
        "since": 0,
        "activities": activities,
        "afk": false
    });

    // Best-effort: the stored settings below still apply to every session,
    // so a gateway that has stopped must not keep them from being written.
    if let Some(gateway) = context.gateway() {
        match gateway.update_presence(presence).await {
            Ok(()) | Err(DiscordError::NotInitialized) => {}
            Err(e) => return Err(e),
        }
    }

    // Build protobuf settings for persistence
    let custom = custom_status_text
        .filter(|text| !text.is_empty())
        .map(|text| {
            let now_ms = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap_or_default()
                .as_millis() as u64;
            let custom = CustomStatus::new(text).with_created_at(now_ms);
            match expires_at_ms {
                Some(expires) => custom.with_expiry(expires),
                None => custom,
            }
        });
    let status_settings = next_status_settings(stored, &status, custom);

    let settings = PreloadedUserSettings::with_status(status_settings);
    let encoded = settings.to_base64();

    // Persist via HTTP API. Discord echoes the full authoritative proto
    // back; parse it so callers can refresh local state and see the
    // `out_of_date` flag (set when the supplied `required_data_version`
    // was stale and the patch was discarded).
    let raw: RawSettingsProtoResponse = context
        .http()
        .patch(
            Route::SettingsProto { version: 1 },
            json!({ "settings": encoded }),
        )
        .await?;

    let settings = decode_settings(&raw.settings)?;

    Ok(SettingsProtoResponse {
        out_of_date: raw.out_of_date,
        settings,
        raw_settings_b64: raw.settings,
    })
}

impl<T: DiscordContext + Send + Sync> StatusOps for T {}

/// Extension trait providing status operations
#[allow(async_fn_in_trait)]
pub trait StatusOps: DiscordContext {
    /// Set the user's online status (online, idle, dnd, or invisible).
    ///
    /// Sends a gateway Presence Update (op 3) with no activity, at once or as
    /// soon as the connection is live. The gateway keeps the presence, so a
    /// reconnect does not reset it; see
    /// [`Gateway::update_presence`](crate::gateway::Gateway::update_presence).
    ///
    /// # Errors
    /// Returns [`DiscordError::NotInitialized`] if the gateway was never
    /// connected or was disconnected. Returns [`DiscordError::WebSocket`] on
    /// send failure.
    async fn set_status(&self, status: UserStatus) -> Result<()> {
        if let Some(gateway) = self.gateway() {
            gateway.send_presence(status).await
        } else {
            Err(DiscordError::NotInitialized)
        }
    }

    /// Set custom status with text (and optionally persist via protobuf API)
    ///
    /// The stored status settings are read first and carried over, so the
    /// user's other status settings (such as "Share your detected
    /// activities") are kept. That makes two requests to the rate-limited
    /// settings-proto endpoint, a GET and the PATCH. The live presence is
    /// updated too while the gateway runs; once it has stopped, the settings
    /// are still stored.
    ///
    /// # Arguments
    /// * `status` - The user status (online, idle, dnd, invisible)
    /// * `custom_status_text` - Optional custom status text (e.g., "Playing
    ///   games")
    /// * `expires_at_ms` - Optional expiration timestamp in milliseconds of
    ///   the custom status
    ///
    /// # Example
    /// ```no_run
    /// use discord_user::operations::StatusOps;
    /// use discord_user::UserStatus;
    ///
    /// # async fn example(user: &discord_user::DiscordUser) -> discord_user::Result<()> {
    /// user.set_custom_status(UserStatus::Online, Some("Working"), None).await?;
    /// # Ok(())
    /// # }
    /// ```
    async fn set_custom_status(
        &self,
        status: UserStatus,
        custom_status_text: Option<&str>,
        expires_at_ms: Option<u64>,
    ) -> Result<SettingsProtoResponse> {
        write_custom_status(self, Some(status), custom_status_text, expires_at_ms).await
    }

    /// Clear the current custom status, keeping the stored status (online,
    /// idle, dnd or invisible) and its expiry.
    ///
    /// Like [`set_custom_status`](StatusOps::set_custom_status), it makes a
    /// GET and a PATCH on the settings-proto endpoint and updates the live
    /// presence when the gateway runs.
    async fn clear_custom_status(&self) -> Result<SettingsProtoResponse> {
        write_custom_status(self, None, None, None).await
    }

    /// Set a custom status with text and/or an emoji, live over the gateway.
    ///
    /// Unlike [`set_custom_status`](StatusOps::set_custom_status) this does not
    /// persist to the settings-proto; the status holds for as long as the
    /// gateway connection is open.
    /// `emoji` is either a raw unicode emoji (e.g. `🎮`) or a custom emoji as
    /// `name:id` (optionally `name:id:animated`).
    ///
    /// # Errors
    /// Returns [`DiscordError::InvalidRequest`] if `emoji` has a `:` but is not
    /// `name:id[:animated]` with a numeric id. Returns
    /// [`DiscordError::NotInitialized`] if the gateway is not connected.
    async fn set_custom_status_with_emoji(
        &self,
        status: UserStatus,
        text: Option<&str>,
        emoji: Option<&str>,
        expires_at_ms: Option<u64>,
    ) -> Result<()> {
        let mut activities = Vec::new();
        if text.is_some() || emoji.is_some() {
            let mut activity = json!({
                "name": "Custom Status",
                "type": 4,
            });
            if let Some(t) = text {
                activity["state"] = json!(t);
            }
            activity["emoji"] = match emoji {
                None => Value::Null,
                Some(e) => activity_emoji(e)?,
            };
            if let Some(expires) = expires_at_ms {
                activity["timestamps"] = json!({ "end": expires });
            }
            activities.push(activity);
        }

        let presence = json!({
            "status": status.as_str(),
            "since": 0,
            "activities": activities,
            "afk": false
        });

        if let Some(gateway) = self.gateway() {
            gateway.update_presence(presence).await?;
        } else {
            return Err(DiscordError::NotInitialized);
        }
        Ok(())
    }

    /// Set a rich presence activity (Playing, Streaming, Listening, Watching,
    /// Competing).
    ///
    /// Sends a gateway Presence Update (op 3) with the given activity and
    /// status. The activity appears in the user's profile visible to
    /// friends and guild members.
    ///
    /// # Example
    /// ```no_run
    /// use discord_user::operations::{ActivityData, StatusOps};
    /// use discord_user::UserStatus;
    ///
    /// # async fn example(user: &discord_user::DiscordUser) -> discord_user::Result<()> {
    /// user.set_activity(ActivityData::playing("Chess"), UserStatus::Online).await?;
    /// # Ok(())
    /// # }
    /// ```
    async fn set_activity(&self, activity: ActivityData, status: UserStatus) -> Result<()> {
        let presence = json!({
            "status": status.as_str(),
            "since": 0,
            "activities": [activity.to_json()],
            "afk": false
        });

        if let Some(gateway) = self.gateway() {
            gateway.update_presence(presence).await?;
        } else {
            return Err(DiscordError::NotInitialized);
        }
        Ok(())
    }

    /// Clear the current activity (removes the "Playing …" badge), keeping the
    /// status.
    ///
    /// # Errors
    /// Returns [`DiscordError::NotInitialized`] if the gateway is not
    /// connected.
    async fn clear_activity(&self, status: UserStatus) -> Result<()> {
        let presence = json!({
            "status": status.as_str(),
            "since": 0,
            "activities": [],
            "afk": false
        });

        if let Some(gateway) = self.gateway() {
            gateway.update_presence(presence).await?;
        } else {
            return Err(DiscordError::NotInitialized);
        }
        Ok(())
    }

    /// Edit the current user's profile.
    ///
    /// Only fields set to `Some(...)` on `req` are sent; unset fields are left
    /// unchanged.  Returns the updated [`User`] object.
    async fn edit_profile(&self, req: EditProfileRequest) -> Result<User> {
        self.http().patch(Route::UpdateMe, req).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn stored() -> StatusSettings {
        StatusSettings::new("dnd")
            .with_custom_status(CustomStatus::new("old"))
            .with_show_current_game(true)
            .with_status_expires_at(2_000)
            .with_status_created_at(1_000)
    }

    #[test]
    fn the_stored_activity_sharing_setting_is_kept() {
        for show_current_game in [None, Some(false), Some(true)] {
            let mut stored = stored();
            stored.show_current_game = show_current_game;
            let next = next_status_settings(Some(stored), "online", None);
            assert_eq!(
                next.show_current_game, show_current_game,
                "a custom-status change must not touch activity sharing"
            );
        }
    }

    #[test]
    fn the_status_expiry_is_kept_only_for_the_same_status() {
        let custom = CustomStatus::new("new").with_expiry(9_000);
        let same = next_status_settings(Some(stored()), "dnd", Some(custom.clone()));
        assert_eq!(same.status_expires_at_ms, Some(2_000));
        assert_eq!(same.status_created_at_ms, Some(1_000));
        assert_eq!(same.custom_status, Some(custom.clone()));

        let changed = next_status_settings(Some(stored()), "idle", Some(custom));
        assert_eq!(changed.status, "idle");
        assert_eq!(
            changed.status_expires_at_ms, None,
            "the old status's expiry must not end the new status"
        );
        assert_eq!(changed.status_created_at_ms, None);
    }

    #[test]
    fn a_custom_status_expiry_stays_in_the_custom_status() {
        let custom = CustomStatus::new("brb").with_expiry(9_000);
        let next = next_status_settings(None, "online", Some(custom));
        assert_eq!(next.status_expires_at_ms, None);
        assert_eq!(next.status_created_at_ms, None);
        assert_eq!(next.show_current_game, None);
        assert_eq!(
            next.custom_status.and_then(|c| c.expires_at_ms),
            Some(9_000)
        );
    }

    #[test]
    fn clearing_drops_only_the_custom_status() {
        let next = next_status_settings(Some(stored()), "dnd", None);
        assert_eq!(next.custom_status, None);
        assert_eq!(next.show_current_game, Some(true));
    }

    #[test]
    fn activity_emoji_reads_unicode_and_custom_emoji() {
        assert_eq!(activity_emoji("🎮").unwrap(), json!({ "name": "🎮" }));
        assert_eq!(
            activity_emoji("wave:749054660769218631").unwrap(),
            json!({ "name": "wave", "id": "749054660769218631", "animated": false })
        );
        assert_eq!(
            activity_emoji("dance:749054660769218631:true").unwrap(),
            json!({ "name": "dance", "id": "749054660769218631", "animated": true })
        );
    }

    #[test]
    fn activity_emoji_rejects_a_malformed_custom_emoji() {
        for emoji in ["smile:", ":1", "smile:abc", "a:1:true:x", "smile:-1"] {
            assert!(
                matches!(activity_emoji(emoji), Err(DiscordError::InvalidRequest(_))),
                "{emoji:?} must be refused, not sent"
            );
        }
    }
}
