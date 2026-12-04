//! Application command (slash command) CRUD and interaction response
//! operations.

use std::future::Future;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use serde_json::json;
use tokio::sync::mpsc;

use crate::error::DiscordError;
use crate::events::{DispatchEvent, EventEmitter};
use crate::gateway::Gateway;
use crate::typed_events::{InteractionFailureEvent, InteractionSuccessEvent};
use crate::types::ids::DISCORD_EPOCH_MS;
use crate::{context::DiscordContext, error::Result, route::Route, types::*};

impl<T: DiscordContext + Send + Sync> SlashCommandOps for T {}

/// Extension trait providing application command CRUD and interaction
/// callbacks.
#[allow(async_fn_in_trait)]
pub trait SlashCommandOps: DiscordContext {
    // ── Global commands ──────────────────────────────────────────────────────

    /// List all global application commands for this application.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn get_global_commands(
        &self,
        application_id: &ApplicationId,
    ) -> Result<Vec<ApplicationCommand>> {
        self.http()
            .get(Route::GetGlobalCommands {
                application_id: application_id.get(),
            })
            .await
    }

    /// Create a new global application command.
    ///
    /// Global commands propagate to all guilds after up to 1 hour.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn create_global_command(
        &self,
        application_id: &ApplicationId,
        req: CreateCommandRequest,
    ) -> Result<ApplicationCommand> {
        self.http()
            .post(
                Route::CreateGlobalCommand {
                    application_id: application_id.get(),
                },
                req,
            )
            .await
    }

    /// Get a single global application command by ID.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure or if the command is not
    /// found.
    async fn get_global_command(
        &self,
        application_id: &ApplicationId,
        command_id: &CommandId,
    ) -> Result<ApplicationCommand> {
        self.http()
            .get(Route::GetGlobalCommand {
                application_id: application_id.get(),
                command_id: command_id.get(),
            })
            .await
    }

    /// Edit an existing global application command.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn edit_global_command(
        &self,
        application_id: &ApplicationId,
        command_id: &CommandId,
        req: EditCommandRequest,
    ) -> Result<ApplicationCommand> {
        self.http()
            .patch(
                Route::EditGlobalCommand {
                    application_id: application_id.get(),
                    command_id: command_id.get(),
                },
                req,
            )
            .await
    }

    /// Delete a global application command.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn delete_global_command(
        &self,
        application_id: &ApplicationId,
        command_id: &CommandId,
    ) -> Result<()> {
        self.http()
            .delete(Route::DeleteGlobalCommand {
                application_id: application_id.get(),
                command_id: command_id.get(),
            })
            .await
    }

    /// Bulk overwrite all global commands (replaces the entire list
    /// atomically).
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn bulk_overwrite_global_commands(
        &self,
        application_id: &ApplicationId,
        commands: Vec<CreateCommandRequest>,
    ) -> Result<Vec<ApplicationCommand>> {
        self.http()
            .put(
                Route::BulkOverwriteGlobalCommands {
                    application_id: application_id.get(),
                },
                commands,
            )
            .await
    }

    // ── Guild commands ───────────────────────────────────────────────────────

    /// List all application commands registered in a specific guild.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn get_guild_commands(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
    ) -> Result<Vec<ApplicationCommand>> {
        self.http()
            .get(Route::GetGuildCommands {
                application_id: application_id.get(),
                guild_id: guild_id.get(),
            })
            .await
    }

    /// Create a new guild-specific application command.
    ///
    /// Guild commands are available immediately (no propagation delay).
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn create_guild_command(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
        req: CreateCommandRequest,
    ) -> Result<ApplicationCommand> {
        self.http()
            .post(
                Route::CreateGuildCommand {
                    application_id: application_id.get(),
                    guild_id: guild_id.get(),
                },
                req,
            )
            .await
    }

    /// Edit an existing guild-specific application command.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn edit_guild_command(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
        command_id: &CommandId,
        req: EditCommandRequest,
    ) -> Result<ApplicationCommand> {
        self.http()
            .patch(
                Route::EditGuildCommand {
                    application_id: application_id.get(),
                    guild_id: guild_id.get(),
                    command_id: command_id.get(),
                },
                req,
            )
            .await
    }

    /// Delete a guild-specific application command.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn delete_guild_command(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
        command_id: &CommandId,
    ) -> Result<()> {
        self.http()
            .delete(Route::DeleteGuildCommand {
                application_id: application_id.get(),
                guild_id: guild_id.get(),
                command_id: command_id.get(),
            })
            .await
    }

    /// Bulk overwrite all guild commands for a guild (replaces the entire list
    /// atomically).
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn bulk_overwrite_guild_commands(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
        commands: Vec<CreateCommandRequest>,
    ) -> Result<Vec<ApplicationCommand>> {
        self.http()
            .put(
                Route::BulkOverwriteGuildCommands {
                    application_id: application_id.get(),
                    guild_id: guild_id.get(),
                },
                commands,
            )
            .await
    }

    // ── Interaction responses ─────────────────────────────────────────────────

    /// Respond to an incoming interaction.
    ///
    /// Must be called within 3 seconds of receiving the interaction.
    /// Common response types:
    /// - `4` = `CHANNEL_MESSAGE_WITH_SOURCE` (send a message)
    /// - `5` = `DEFERRED_CHANNEL_MESSAGE_WITH_SOURCE` (show loading state)
    /// - `6` = `DEFERRED_UPDATE_MESSAGE` (for component interactions)
    /// - `7` = `UPDATE_MESSAGE` (edit the original component message)
    /// - `9` = `MODAL` (show a modal form)
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure or if the 3-second window
    /// has passed.
    async fn create_interaction_response(
        &self,
        interaction_id: &InteractionId,
        interaction_token: &str,
        req: CreateInteractionResponseRequest,
    ) -> Result<()> {
        self.http()
            .post_no_response(
                Route::CreateInteractionResponse {
                    interaction_id: interaction_id.get(),
                    interaction_token,
                },
                req,
            )
            .await
    }

    /// Get the original response message for an interaction.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn get_original_interaction_response(
        &self,
        application_id: &ApplicationId,
        interaction_token: &str,
    ) -> Result<Message> {
        self.http()
            .get(Route::GetOriginalInteractionResponse {
                application_id: application_id.get(),
                interaction_token,
            })
            .await
    }

    /// Edit the original response message for an interaction.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn edit_original_interaction_response(
        &self,
        application_id: &ApplicationId,
        interaction_token: &str,
        req: CreateFollowupMessageRequest,
    ) -> Result<Message> {
        self.http()
            .patch(
                Route::EditOriginalInteractionResponse {
                    application_id: application_id.get(),
                    interaction_token,
                },
                req,
            )
            .await
    }

    /// Delete the original response message for an interaction.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn delete_original_interaction_response(
        &self,
        application_id: &ApplicationId,
        interaction_token: &str,
    ) -> Result<()> {
        self.http()
            .delete(Route::DeleteOriginalInteractionResponse {
                application_id: application_id.get(),
                interaction_token,
            })
            .await
    }

    /// Create a followup message after an initial deferred response.
    ///
    /// Interaction tokens are valid for 15 minutes after the original response.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn create_followup_message(
        &self,
        application_id: &ApplicationId,
        interaction_token: &str,
        req: CreateFollowupMessageRequest,
    ) -> Result<Message> {
        self.http()
            .post(
                Route::CreateFollowupMessage {
                    application_id: application_id.get(),
                    interaction_token,
                },
                req,
            )
            .await
    }

    /// Edit an existing followup message.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn edit_followup_message(
        &self,
        application_id: &ApplicationId,
        interaction_token: &str,
        message_id: &MessageId,
        req: CreateFollowupMessageRequest,
    ) -> Result<Message> {
        self.http()
            .patch(
                Route::EditFollowupMessage {
                    application_id: application_id.get(),
                    interaction_token,
                    message_id: message_id.get(),
                },
                req,
            )
            .await
    }

    /// Delete a followup message.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn delete_followup_message(
        &self,
        application_id: &ApplicationId,
        interaction_token: &str,
        message_id: &MessageId,
    ) -> Result<()> {
        self.http()
            .delete(Route::DeleteFollowupMessage {
                application_id: application_id.get(),
                interaction_token,
                message_id: message_id.get(),
            })
            .await
    }

    // ── Typed convenience wrappers ────────────────────────────────────────────

    /// Respond to an interaction with a visible message (type 4).
    ///
    /// Mirrors serenity's `interaction.create_response(ctx,
    /// CreateInteractionResponse::Message(...))`.
    async fn respond_with_message(
        &self,
        interaction_id: &InteractionId,
        interaction_token: &str,
        content: &str,
    ) -> Result<()> {
        self.create_interaction_response(
            interaction_id,
            interaction_token,
            CreateInteractionResponseRequest::message(content),
        )
        .await
    }

    /// Respond to an interaction with an ephemeral message visible only to the
    /// invoker (type 4, flag 64).
    ///
    /// Mirrors serenity's `CreateInteractionResponseMessage::ephemeral(true)`.
    async fn respond_ephemeral(
        &self,
        interaction_id: &InteractionId,
        interaction_token: &str,
        content: &str,
    ) -> Result<()> {
        self.create_interaction_response(
            interaction_id,
            interaction_token,
            CreateInteractionResponseRequest::ephemeral(content),
        )
        .await
    }

    /// Defer an interaction response, showing a "thinking…" indicator (type 5).
    /// Follow up later using [`create_followup_message`].
    ///
    /// Mirrors serenity's `CreateInteractionResponse::Defer(...)`.
    async fn defer_interaction(
        &self,
        interaction_id: &InteractionId,
        interaction_token: &str,
    ) -> Result<()> {
        self.create_interaction_response(
            interaction_id,
            interaction_token,
            CreateInteractionResponseRequest::defer(),
        )
        .await
    }

    // ── Application command permissions ──────────────────────────────────────

    /// Get permissions for a single guild application command.
    ///
    /// `GET /applications/{app_id}/guilds/{gid}/commands/{cid}/permissions`
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn get_application_command_permissions(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
        command_id: &CommandId,
    ) -> Result<serde_json::Value> {
        self.http()
            .get(Route::ApplicationCommandPermissions {
                application_id: application_id.get(),
                guild_id: guild_id.get(),
                command_id: Some(command_id.get()),
            })
            .await
    }

    /// Get permissions for all application commands in a guild.
    ///
    /// `GET /applications/{app_id}/guilds/{gid}/commands/permissions`
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure.
    async fn get_all_application_command_permissions(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
    ) -> Result<Vec<serde_json::Value>> {
        self.http()
            .get(Route::ApplicationCommandPermissions {
                application_id: application_id.get(),
                guild_id: guild_id.get(),
                command_id: None,
            })
            .await
    }

    /// Edit permissions for a single guild application command.
    ///
    /// `PUT /applications/{app_id}/guilds/{gid}/commands/{cid}/permissions`
    ///
    /// Requires a Bearer token from OAuth2 with the
    /// `applications.commands.permissions.update` scope.
    ///
    /// # Errors
    /// Returns [`DiscordError::Http`] on HTTP failure or when the caller lacks
    /// the required Bearer token.
    async fn edit_application_command_permissions(
        &self,
        application_id: &ApplicationId,
        guild_id: &GuildId,
        command_id: &CommandId,
        permissions: Vec<serde_json::Value>,
    ) -> Result<serde_json::Value> {
        #[derive(serde::Serialize)]
        struct Body {
            permissions: Vec<serde_json::Value>,
        }
        self.http()
            .put(
                Route::ApplicationCommandPermissions {
                    application_id: application_id.get(),
                    guild_id: guild_id.get(),
                    command_id: Some(command_id.get()),
                },
                Body { permissions },
            )
            .await
    }

    // ── Invoking commands as a user ──────────────────────────────────────────

    /// Run an application (slash) command as this user, as the Discord
    /// client does, and wait for Discord's verdict on it.
    ///
    /// Sends `POST /interactions` with an APPLICATION_COMMAND (type 2) body
    /// for `channel_id`, in `guild_id` (`None` in a DM), carrying the gateway
    /// session's id and a fresh nonce. `data` is the interaction's `data` as
    /// the client builds it from the command: its `id`, `version`, `name`,
    /// `type` and `options`, and the `application_command` it echoes.
    ///
    /// Then it waits up to `timeout` for the INTERACTION_SUCCESS or
    /// INTERACTION_FAILURE with that nonce, read from [`Self::events`], which a
    /// [`DiscordUser`](crate::DiscordUser) feeds from its gateway. Whether it
    /// arrives before or after INTERACTION_CREATE, or before the POST
    /// returns, makes no difference. The inner result is `Ok(success)`, or
    /// `Err(failure)` when the command failed, with `reason_code` saying why.
    ///
    /// # Errors
    /// [`DiscordError::NotInitialized`] without a gateway session (before
    /// READY); the POST's error, after which the command did not run or its
    /// outcome is unknown (see [`DiscordError::is_outcome_unknown`]); and
    /// [`DiscordError::Timeout`] when neither event arrives in time.
    async fn invoke_application_command(
        &self,
        application_id: &ApplicationId,
        guild_id: Option<&GuildId>,
        channel_id: &ChannelId,
        data: serde_json::Value,
        timeout: Duration,
    ) -> Result<std::result::Result<InteractionSuccessEvent, InteractionFailureEvent>> {
        let session_id = self
            .gateway()
            .and_then(Gateway::session_snapshot)
            .ok_or(DiscordError::NotInitialized)?
            .session_id;
        let nonce = interaction_nonce();
        let mut body = json!({
            "type": 2,
            "application_id": application_id,
            "channel_id": channel_id,
            "session_id": session_id,
            "data": data,
            "nonce": nonce,
            "analytics_location": "slash_ui",
        });
        if let Some(guild_id) = guild_id {
            body["guild_id"] = json!(guild_id);
        }
        let post = self
            .http()
            .post_no_response(Route::Custom("interactions".into()), body);
        interaction_outcome(self.events(), &nonce, post, timeout).await
    }
}

/// A nonce for an interaction: a snowflake of the current millisecond, as the
/// Discord client mints them, with a per-process count in the low bits so two
/// calls in one millisecond differ.
fn interaction_nonce() -> String {
    static COUNT: AtomicU64 = AtomicU64::new(0);
    let now_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |elapsed| elapsed.as_millis() as u64);
    let count = COUNT.fetch_add(1, Ordering::Relaxed) & 0x3f_ffff;
    ((now_ms.saturating_sub(DISCORD_EPOCH_MS) << 22) | count).to_string()
}

/// Sends `post` and waits up to `timeout`, from when it returns, for the
/// INTERACTION_SUCCESS or INTERACTION_FAILURE on `events` that carries
/// `nonce`.
///
/// The listener is in place before `post` runs, since the verdict can
/// arrive on the gateway before the POST's answer.
async fn interaction_outcome(
    events: &EventEmitter,
    nonce: &str,
    post: impl Future<Output = Result<()>>,
    timeout: Duration,
) -> Result<std::result::Result<InteractionSuccessEvent, InteractionFailureEvent>> {
    let (tx, mut rx) = mpsc::unbounded_channel::<DispatchEvent>();
    let wanted = nonce.to_string();
    let _subscriptions = events
        .on_events(
            "INTERACTION_SUCCESS INTERACTION_FAILURE",
            move |event: DispatchEvent| {
                if event.data["nonce"].as_str() == Some(wanted.as_str()) {
                    let _ = tx.send(event);
                }
            },
        )
        .await;
    post.await?;
    let event = tokio::time::timeout(timeout, rx.recv())
        .await
        .ok()
        .flatten()
        .ok_or(DiscordError::Timeout)?;
    if event.event_type == "INTERACTION_SUCCESS" {
        Ok(Ok(serde_json::from_value(event.data)?))
    } else {
        Ok(Err(serde_json::from_value(event.data)?))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn dispatch(event_type: &str, data: serde_json::Value) -> DispatchEvent {
        DispatchEvent::new(event_type.to_string(), data)
    }

    #[tokio::test]
    async fn the_outcome_is_the_one_with_our_nonce_whenever_it_arrives() {
        let events = EventEmitter::new();
        // The verdict lands while the POST is still in flight, after another
        // invocation's and after INTERACTION_CREATE.
        let post = async {
            events
                .dispatch(dispatch(
                    "INTERACTION_SUCCESS",
                    json!({ "id": "1", "nonce": "other" }),
                ))
                .await;
            events
                .dispatch(dispatch(
                    "INTERACTION_CREATE",
                    json!({ "id": "2", "nonce": "ours" }),
                ))
                .await;
            events
                .dispatch(dispatch(
                    "INTERACTION_FAILURE",
                    json!({ "id": "2", "nonce": "ours", "reason_code": 2 }),
                ))
                .await;
            Ok(())
        };
        let outcome = interaction_outcome(&events, "ours", post, Duration::from_secs(5))
            .await
            .expect("the verdict arrived");
        let failure = outcome.expect_err("ours failed; the success was another nonce's");
        assert_eq!((failure.id.as_str(), failure.reason_code), ("2", Some(2)));

        let late = events.clone();
        tokio::spawn(async move {
            late.dispatch(dispatch(
                "INTERACTION_SUCCESS",
                json!({ "id": "3", "nonce": "after" }),
            ))
            .await;
        });
        let outcome =
            interaction_outcome(&events, "after", async { Ok(()) }, Duration::from_secs(5))
                .await
                .expect("a verdict after the POST is waited for");
        assert_eq!(outcome.map(|success| success.id).ok().as_deref(), Some("3"));

        let silent =
            interaction_outcome(&events, "none", async { Ok(()) }, Duration::from_millis(10));
        assert!(matches!(silent.await, Err(DiscordError::Timeout)));
        let refused = interaction_outcome(
            &events,
            "none",
            async { Err(DiscordError::InvalidRequest("refused".to_string())) },
            Duration::from_secs(5),
        );
        assert!(
            matches!(refused.await, Err(DiscordError::InvalidRequest(_))),
            "a failed POST is returned, not waited out"
        );
    }

    #[test]
    fn nonces_are_distinct_snowflakes_of_now() {
        let first: u64 = interaction_nonce().parse().expect("a nonce is a snowflake");
        let second: u64 = interaction_nonce().parse().expect("a nonce is a snowflake");
        assert_ne!(first, second, "two nonces in one millisecond still differ");
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |elapsed| elapsed.as_millis() as u64);
        let minted_ms = (first >> 22) + DISCORD_EPOCH_MS;
        assert!(
            minted_ms.abs_diff(now_ms) < 60_000,
            "the nonce encodes the current time, got {minted_ms} at {now_ms}"
        );
    }
}
