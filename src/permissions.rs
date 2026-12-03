//! Effective permission calculation.
//!
//! Computes the permissions a member actually has in a channel, accounting for:
//! 1. Guild owner always has all permissions.
//! 2. Guild-wide role permissions (@everyone role + member roles);
//!    `ADMINISTRATOR` grants all permissions.
//! 3. Channel-level permission overwrites (@everyone overwrite, then role
//!    overwrites, then member overwrite).
//! 4. Implicit rules: a timed-out member keeps only `VIEW_CHANNEL` and
//!    `READ_MESSAGE_HISTORY`; without `VIEW_CHANNEL` nothing is left; outside
//!    threads, without `SEND_MESSAGES` the send-related permissions
//!    (`SEND_TTS_MESSAGES`, `MENTION_EVERYONE`, `ATTACH_FILES`,
//!    `EMBED_LINKS`) are gone too.
//!
//! # Example
//! ```
//! use discord_user::{
//!     permissions::compute_permissions,
//!     types::{Channel, Member, PermissionOverwrite, Permissions, Role},
//! };
//!
//! // Given a member, their guild roles, a channel, and the guild owner ID,
//! // compute effective permissions:
//! // let perms = compute_permissions(&member, &guild_roles, &channel, owner_id);
//! // if perms.contains(Permissions::SEND_MESSAGES) { ... }
//! ```

use crate::types::{Channel, ChannelType, Member, Permissions, Role};

/// Compute the effective [`Permissions`] a `member` has in a `channel`.
///
/// # Arguments
/// * `member`      – The guild member whose permissions to calculate (`user`
///   or `user_id` identifies it).
/// * `guild_roles` – All roles defined in the guild, including @everyone
///   (used to look up role permissions).
/// * `channel`     – The channel (supplies permission overwrites). When its
///   `guild_id` is missing, the @everyone role is found in `guild_roles`.
/// * `owner_id`    – The guild owner's user ID (always gets `ADMINISTRATOR`).
pub fn compute_permissions(
    member: &Member,
    guild_roles: &[Role],
    channel: &Channel,
    owner_id: &str,
) -> Permissions {
    // Members from a deduplicated READY carry `user_id` instead of `user`.
    let member_id = member
        .user
        .as_ref()
        .map(|u| u.id.as_str())
        .or(member.user_id.as_deref());

    // --- Step 1: Guild owner bypasses everything ---
    if member_id == Some(owner_id) {
        return Permissions::all();
    }

    // --- Step 2: Base permissions from @everyone role ---
    // The @everyone role id is the guild id. Channels nested in a guild
    // payload have no `guild_id`, so fall back to the roles themselves.
    let everyone_id = channel
        .guild_id
        .as_deref()
        .or_else(|| everyone_role_id(guild_roles))
        .unwrap_or("");
    let mut base = Permissions::empty();
    for role in guild_roles {
        if role.id == everyone_id {
            base |= parse_perms(&role.permissions);
        }
    }

    // --- Step 3: Apply member's other roles ---
    let member_role_ids: std::collections::HashSet<&str> =
        member.roles.iter().map(String::as_str).collect();
    for role in guild_roles {
        if member_role_ids.contains(role.id.as_str()) {
            base |= parse_perms(&role.permissions);
        }
    }

    // Administrator bypasses channel overwrites ---
    if base.contains(Permissions::ADMINISTRATOR) {
        return Permissions::all();
    }

    // --- Step 4: Channel overwrites ---
    // 4a. @everyone overwrite. `remove`, not `&= !`: bitflags' `!` also
    // clears bits this crate does not name.
    for ow in &channel.permission_overwrites {
        if ow.overwrite_type == 0 && ow.id == everyone_id {
            base.remove(parse_perms(&ow.deny));
            base |= parse_perms(&ow.allow);
        }
    }

    // 4b. Role overwrites (accumulated in one pass to respect deny/allow order)
    let mut role_allow = Permissions::empty();
    let mut role_deny = Permissions::empty();
    for ow in &channel.permission_overwrites {
        if ow.overwrite_type == 0 && member_role_ids.contains(ow.id.as_str()) {
            role_deny |= parse_perms(&ow.deny);
            role_allow |= parse_perms(&ow.allow);
        }
    }
    base.remove(role_deny);
    base |= role_allow;

    // 4c. Member-specific overwrite
    for ow in &channel.permission_overwrites {
        if ow.overwrite_type == 1 && Some(ow.id.as_str()) == member_id {
            base.remove(parse_perms(&ow.deny));
            base |= parse_perms(&ow.allow);
        }
    }

    // --- Step 5: Implicit rules (Discord's "Implicit Permissions") ---
    if member.is_timed_out() {
        base &= Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY;
    }
    if !base.contains(Permissions::VIEW_CHANNEL) {
        return Permissions::empty();
    }
    // Threads gate sending on SEND_MESSAGES_IN_THREADS; Discord documents no
    // implied denials for them, so they keep what the overwrites give.
    let is_thread = matches!(
        channel.channel_type,
        ChannelType::AnnouncementThread | ChannelType::PublicThread | ChannelType::PrivateThread
    );
    if !is_thread && !base.contains(Permissions::SEND_MESSAGES) {
        base.remove(
            Permissions::SEND_TTS_MESSAGES
                | Permissions::MENTION_EVERYONE
                | Permissions::ATTACH_FILES
                | Permissions::EMBED_LINKS,
        );
    }

    base
}

/// Returns the id of the @everyone role among `guild_roles`.
///
/// The @everyone role sits at position 0 and is created with the guild,
/// sharing its snowflake; every other role is created later and so gets a
/// larger one. Snowflakes differ in length, so they are compared as numbers.
/// Without a position-0 role there is no @everyone to find, rather than the
/// oldest other role standing in for it and granting its permissions to all.
fn everyone_role_id(guild_roles: &[Role]) -> Option<&str> {
    guild_roles
        .iter()
        .filter(|role| role.position == 0)
        .filter_map(|role| Some((role.id.parse::<u64>().ok()?, role.id.as_str())))
        .min_by_key(|&(snowflake, _)| snowflake)
        .map(|(_, id)| id)
}

/// Parse a Discord permission bitfield string (decimal or empty) into
/// [`Permissions`], keeping bits this crate does not name.
pub fn parse_perms(s: &str) -> Permissions {
    if s.is_empty() {
        return Permissions::empty();
    }
    s.parse::<u64>()
        .map(Permissions::from_bits_retain)
        .unwrap_or(Permissions::empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::types::{
        Channel, ChannelType, Member, PermissionOverwrite, Permissions, Role, User,
    };

    /// VIEW_CHANNEL, without which a member has no channel permission.
    const VIEW: u64 = Permissions::VIEW_CHANNEL.bits();

    fn make_user(id: &str) -> User {
        User {
            id: id.to_string(),
            username: "test".to_string(),
            discriminator: "0000".to_string(),
            ..Default::default()
        }
    }

    fn make_member(user_id: &str, roles: Vec<String>) -> Member {
        Member {
            user: Some(make_user(user_id)),
            roles,
            ..Default::default()
        }
    }

    fn make_role(id: &str, permissions: u64) -> Role {
        Role {
            id: id.to_string(),
            name: "test".to_string(),
            color: 0,
            hoist: false,
            icon: None,
            unicode_emoji: None,
            position: 0,
            permissions: permissions.to_string(),
            managed: false,
            mentionable: false,
            flags: 0,
            tags: None,
            colors: None,
        }
    }

    fn make_channel(guild_id: &str, overwrites: Vec<PermissionOverwrite>) -> Channel {
        Channel {
            id: "chan1".to_string(),
            guild_id: Some(guild_id.to_string()),
            channel_type: ChannelType::GuildText,
            name: Some("general".to_string()),
            position: Some(0),
            permission_overwrites: overwrites,
            ..Default::default()
        }
    }

    #[test]
    fn owner_gets_all_permissions() {
        let member = make_member("owner1", vec![]);
        let roles = vec![make_role("guild1", 0)]; // @everyone with no perms
        let channel = make_channel("guild1", vec![]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert_eq!(perms, Permissions::all());
    }

    #[test]
    fn base_permissions_from_everyone_role() {
        let member = make_member("user1", vec![]);
        let send_msgs = VIEW | Permissions::SEND_MESSAGES.bits();
        let roles = vec![make_role("guild1", send_msgs)]; // @everyone id == guild_id
        let channel = make_channel("guild1", vec![]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert!(perms.contains(Permissions::SEND_MESSAGES));
    }

    #[test]
    fn channel_overwrite_denies_permission() {
        let member = make_member("user1", vec![]);
        let send_msgs = Permissions::SEND_MESSAGES.bits();
        let roles = vec![make_role("guild1", VIEW | send_msgs)];
        let ow = PermissionOverwrite {
            id: "guild1".to_string(), // @everyone overwrite
            overwrite_type: 0,
            allow: "0".to_string(),
            deny: send_msgs.to_string(),
        };
        let channel = make_channel("guild1", vec![ow]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert!(!perms.contains(Permissions::SEND_MESSAGES));
    }

    #[test]
    fn member_overwrite_grants_permission() {
        let member = make_member("user1", vec![]);
        let roles = vec![make_role("guild1", VIEW)]; // no other base perms
        let ow = PermissionOverwrite {
            id: "user1".to_string(),
            overwrite_type: 1, // member overwrite
            allow: Permissions::SEND_MESSAGES.bits().to_string(),
            deny: "0".to_string(),
        };
        let channel = make_channel("guild1", vec![ow]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert!(perms.contains(Permissions::SEND_MESSAGES));
    }

    // Snowflakes of different lengths: as strings "1100..." sorts before
    // "8138...", so only a numeric comparison finds the guild's own id.
    const GUILD_ID: &str = "81384788765712384";
    const NEWER_ROLE_ID: &str = "1100000000000000000";

    #[test]
    fn everyone_role_applies_without_channel_guild_id() {
        let member = make_member("user1", vec![]);
        let roles = vec![
            make_role(NEWER_ROLE_ID, Permissions::BAN_MEMBERS.bits()),
            make_role(GUILD_ID, VIEW | Permissions::SEND_MESSAGES.bits()),
        ];
        let mut channel = make_channel(GUILD_ID, vec![]);
        channel.guild_id = None; // Channels nested in a guild payload have none.
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert!(
            perms.contains(Permissions::SEND_MESSAGES),
            "@everyone has the guild's id, the smallest role snowflake; got {perms:?}"
        );
        assert!(
            !perms.contains(Permissions::BAN_MEMBERS),
            "the member does not have the newer role; got {perms:?}"
        );
    }

    #[test]
    fn everyone_overwrite_applies_without_channel_guild_id() {
        let member = make_member("user1", vec![]);
        let roles = vec![make_role(NEWER_ROLE_ID, 0), make_role(GUILD_ID, VIEW)];
        let ow = PermissionOverwrite {
            id: GUILD_ID.to_string(),
            overwrite_type: 0,
            allow: Permissions::SEND_MESSAGES.bits().to_string(),
            deny: "0".to_string(),
        };
        let mut channel = make_channel(GUILD_ID, vec![ow]);
        channel.guild_id = None;
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert!(
            perms.contains(Permissions::SEND_MESSAGES),
            "the @everyone overwrite must allow SEND_MESSAGES; got {perms:?}"
        );
    }

    #[test]
    fn member_with_only_user_id_is_recognised() {
        // Members from a deduplicated READY carry `user_id` instead of `user`.
        let member = Member {
            user_id: Some("user1".to_string()),
            ..Default::default()
        };
        let roles = vec![make_role("guild1", VIEW)];
        let ow = PermissionOverwrite {
            id: "user1".to_string(),
            overwrite_type: 1,
            allow: Permissions::SEND_MESSAGES.bits().to_string(),
            deny: "0".to_string(),
        };
        let channel = make_channel("guild1", vec![ow]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert!(
            perms.contains(Permissions::SEND_MESSAGES),
            "member overwrite: {perms:?}"
        );
        let perms = compute_permissions(&member, &roles, &channel, "user1");
        assert_eq!(perms, Permissions::all(), "the owner bypasses every check");
    }

    #[test]
    fn a_role_list_without_everyone_grants_nobody_its_oldest_role() {
        let member = make_member("user1", vec![]);
        let mut moderator = make_role("5", VIEW | Permissions::BAN_MEMBERS.bits());
        moderator.position = 3;
        let mut channel = make_channel(GUILD_ID, vec![]);
        channel.guild_id = None;
        let perms = compute_permissions(&member, &[moderator], &channel, "owner1");
        assert!(
            !perms.contains(Permissions::BAN_MEMBERS),
            "only a position-0 role can be @everyone; got {perms:?}"
        );
    }

    fn text_permissions() -> u64 {
        (Permissions::VIEW_CHANNEL
            | Permissions::READ_MESSAGE_HISTORY
            | Permissions::SEND_MESSAGES
            | Permissions::EMBED_LINKS
            | Permissions::ATTACH_FILES
            | Permissions::ADD_REACTIONS)
            .bits()
    }

    #[test]
    fn a_timed_out_member_can_only_view_and_read_history() {
        let mut member = make_member("user1", vec![]);
        let tomorrow = chrono::Utc::now() + chrono::Duration::days(1);
        member.communication_disabled_until = Some(tomorrow.to_rfc3339());
        let roles = vec![make_role("guild1", text_permissions())];
        let channel = make_channel("guild1", vec![]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert_eq!(
            perms,
            Permissions::VIEW_CHANNEL | Permissions::READ_MESSAGE_HISTORY
        );

        let yesterday = chrono::Utc::now() - chrono::Duration::days(1);
        member.communication_disabled_until = Some(yesterday.to_rfc3339());
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert!(
            perms.contains(Permissions::SEND_MESSAGES),
            "an expired timeout no longer applies; got {perms:?}"
        );

        member.communication_disabled_until = Some(tomorrow.to_rfc3339());
        let admin = make_role("guild1", Permissions::ADMINISTRATOR.bits());
        let perms = compute_permissions(&member, &[admin], &channel, "owner1");
        assert_eq!(perms, Permissions::all(), "administrators are exempt");
    }

    #[test]
    fn without_view_channel_nothing_is_left() {
        let member = make_member("user1", vec!["mod".to_string()]);
        let roles = vec![
            make_role("guild1", text_permissions()),
            make_role("mod", Permissions::MANAGE_MESSAGES.bits()),
        ];
        let ow = PermissionOverwrite {
            id: "guild1".to_string(),
            overwrite_type: 0,
            allow: "0".to_string(),
            deny: VIEW.to_string(),
        };
        let channel = make_channel("guild1", vec![ow]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert_eq!(perms, Permissions::empty());
    }

    #[test]
    fn without_send_messages_the_send_related_permissions_go() {
        let member = make_member("user1", vec![]);
        let all_text = text_permissions()
            | (Permissions::SEND_TTS_MESSAGES | Permissions::MENTION_EVERYONE).bits();
        let roles = vec![make_role("guild1", all_text)];
        let ow = PermissionOverwrite {
            id: "guild1".to_string(),
            overwrite_type: 0,
            allow: "0".to_string(),
            deny: Permissions::SEND_MESSAGES.bits().to_string(),
        };
        let channel = make_channel("guild1", vec![ow.clone()]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert_eq!(
            perms,
            Permissions::VIEW_CHANNEL
                | Permissions::READ_MESSAGE_HISTORY
                | Permissions::ADD_REACTIONS
        );

        let mut thread = make_channel("guild1", vec![ow]);
        thread.channel_type = ChannelType::PublicThread;
        let perms = compute_permissions(&member, &roles, &thread, "owner1");
        assert!(
            perms.contains(Permissions::ATTACH_FILES),
            "threads send with SEND_MESSAGES_IN_THREADS; got {perms:?}"
        );
    }

    #[test]
    fn permission_bits_newer_than_the_crate_are_kept() {
        const NEWER: u64 = 1 << 60;
        assert_eq!(parse_perms(&NEWER.to_string()).bits(), NEWER);

        let member = make_member("user1", vec![]);
        let roles = vec![make_role(
            "guild1",
            VIEW | NEWER | Permissions::SEND_MESSAGES.bits(),
        )];
        let ow = PermissionOverwrite {
            id: "guild1".to_string(),
            overwrite_type: 0,
            allow: "0".to_string(),
            deny: Permissions::SEND_MESSAGES.bits().to_string(),
        };
        let channel = make_channel("guild1", vec![ow]);
        let perms = compute_permissions(&member, &roles, &channel, "owner1");
        assert_eq!(
            perms.bits(),
            VIEW | NEWER,
            "a deny clears only its own bits"
        );
    }
}
