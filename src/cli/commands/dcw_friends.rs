//! `discord dc friend ...` — relationship management (friends / block).

use anyhow::{bail, Result};
use clap::Subcommand;

use crate::cli::api::{Api, WriteApi};
use crate::cli::commands::Ctx;
use crate::cli::config;
use crate::cli::output;
use crate::cli::types::RelationshipDto;

/// Relationship types from `GET /users/@me/relationships`.
const BLOCKED: u8 = 2;
const INCOMING_REQUEST: u8 = 3;

#[derive(Subcommand, Debug)]
pub enum FriendCmd {
    /// Add a friend or accept a pending request by user ID
    Add {
        /// User ID (snowflake) to add or accept
        user: String,
    },

    /// Send a friend request by global username (pomelo)
    Request {
        /// Global username (e.g. `alice` — no discriminator for pomelo accounts)
        username: String,
    },

    /// Accept a pending incoming friend request by user ID
    Accept {
        /// User ID (snowflake) of the pending request to accept
        user: String,
    },

    /// Remove a friend or cancel an outgoing friend request by user ID
    /// (confirmation prompt unless -y)
    Remove {
        /// User ID (snowflake) to unfriend or cancel request for
        user: String,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Block a user by user ID (confirmation prompt unless -y)
    Block {
        /// User ID (snowflake) to block
        user: String,
        /// Skip confirmation prompt
        #[arg(short = 'y', long)]
        yes: bool,
    },

    /// Unblock a user by user ID
    Unblock {
        /// User ID (snowflake) to unblock
        user: String,
    },

    /// Set (or clear) a friend nickname
    Nickname {
        /// User ID (snowflake) of the friend
        user: String,
        /// Nickname text (pass "" to clear)
        nickname: String,
    },
}

pub async fn dispatch(ctx: &Ctx, cmd: FriendCmd) -> Result<()> {
    let token = config::resolve_token(ctx.token_flag.clone())?;
    let api = WriteApi::new(&token);

    match cmd {
        FriendCmd::Add { user } => {
            api.friend_add(&user).await?;
            if ctx.json {
                output::print_json(&serde_json::json!({ "added": user }));
            } else {
                output::success(&format!("Friend request sent / accepted for user {}", user));
            }
        }

        FriendCmd::Request { username } => {
            api.friend_request(&username).await?;
            if ctx.json {
                output::print_json(&serde_json::json!({ "requested": username }));
            } else {
                output::success(&format!("Friend request sent to {}", username));
            }
        }

        FriendCmd::Accept { user } => {
            // The same PUT sends a new request when none is pending.
            let relationships = Api::new(&token).get_relationships().await?;
            if relationship_type(&relationships, &user) != Some(INCOMING_REQUEST) {
                bail!("no pending friend request from user {user}; `dc friend add` sends one");
            }
            api.friend_add(&user).await?;
            if ctx.json {
                output::print_json(&serde_json::json!({ "accepted": user }));
            } else {
                output::success(&format!("Accepted friend request from user {}", user));
            }
        }

        FriendCmd::Remove { user, yes } => {
            // The same DELETE unblocks a blocked user.
            let relationships = Api::new(&token).get_relationships().await?;
            if relationship_type(&relationships, &user) == Some(BLOCKED) {
                bail!("user {user} is blocked; `dc friend unblock` unblocks them");
            }
            if !yes {
                output::confirm(&format!(
                    "Remove friend / cancel request for user {}?",
                    user
                ))?;
            }
            api.friend_remove(&user).await?;
            if ctx.json {
                output::print_json(&serde_json::json!({ "removed": user }));
            } else {
                output::success(&format!(
                    "Removed friend / cancelled request for user {}",
                    user
                ));
            }
        }

        FriendCmd::Block { user, yes } => {
            if !yes {
                output::confirm(&format!("Block user {}?", user))?;
            }
            api.friend_block(&user).await?;
            if ctx.json {
                output::print_json(&serde_json::json!({ "blocked": user }));
            } else {
                output::success(&format!("Blocked user {}", user));
            }
        }

        FriendCmd::Unblock { user } => {
            // The same DELETE removes a friendship of any type.
            let relationships = Api::new(&token).get_relationships().await?;
            if relationship_type(&relationships, &user) != Some(BLOCKED) {
                bail!("user {user} is not blocked; `dc friend remove` removes a friend");
            }
            api.friend_unblock(&user).await?;
            if ctx.json {
                output::print_json(&serde_json::json!({ "unblocked": user }));
            } else {
                output::success(&format!("Unblocked user {}", user));
            }
        }

        FriendCmd::Nickname { user, nickname } => {
            api.friend_set_nickname(&user, &nickname).await?;
            if ctx.json {
                output::print_json(&serde_json::json!({ "user_id": user, "nickname": nickname }));
            } else if nickname.is_empty() {
                output::success(&format!("Cleared nickname for user {}", user));
            } else {
                output::success(&format!("Set nickname for user {} to {:?}", user, nickname));
            }
        }
    }

    Ok(())
}

/// The type of the relationship with `user`, if there is one.
fn relationship_type(relationships: &[RelationshipDto], user: &str) -> Option<u8> {
    relationships.iter().find(|r| r.id == user).map(|r| r.type_)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_blocked_user_reads_as_blocked() {
        let friend = RelationshipDto {
            id: "1".into(),
            type_: 1,
            user: None,
            nickname: None,
            since: None,
        };
        let relationships = [friend];
        assert_eq!(relationship_type(&relationships, "1"), Some(1), "a friend");
        assert_ne!(relationship_type(&relationships, "1"), Some(BLOCKED));
        assert_eq!(relationship_type(&relationships, "2"), None);
    }
}
