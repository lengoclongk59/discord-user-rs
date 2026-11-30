//! Discord relationship types

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use super::User;
use crate::RelationshipType;

/// Relationship between users
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Relationship {
    pub id: String,
    #[serde(rename = "type")]
    pub relationship_type: RelationshipType,
    #[serde(default)]
    pub user: Option<User>,
    #[serde(default)]
    pub nickname: Option<String>,
    #[serde(default)]
    pub since: Option<DateTime<Utc>>,
    #[serde(default)]
    pub user_ignored: bool,
    #[serde(default)]
    pub is_spam_request: bool,
}

impl Relationship {
    /// Check if this is a friend relationship
    pub fn is_friend(&self) -> bool {
        self.relationship_type == RelationshipType::Friend
    }

    /// Check if this is a pending incoming friend request
    pub fn is_pending_incoming(&self) -> bool {
        self.relationship_type == RelationshipType::PendingIncoming
    }

    /// Check if this is a pending outgoing friend request
    pub fn is_pending_outgoing(&self) -> bool {
        self.relationship_type == RelationshipType::PendingOutgoing
    }

    /// Check if user is blocked
    pub fn is_blocked(&self) -> bool {
        self.relationship_type == RelationshipType::Blocked
    }

    /// Get the user ID for this relationship.
    ///
    /// A relationship's `id` is the other user's id, so this is known even
    /// when `user` is missing, as in a READY with deduplicated user objects.
    pub fn get_user_id(&self) -> Option<&str> {
        Some(
            self.user
                .as_ref()
                .map_or(self.id.as_str(), |u| u.id.as_str()),
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn user_id_falls_back_to_the_relationship_id() {
        let deduplicated: Relationship =
            serde_json::from_value(serde_json::json!({ "id": "8", "type": 1, "user_id": "8" }))
                .expect("relationship parses");
        assert_eq!(deduplicated.get_user_id(), Some("8"));
    }
}
