//! `discord dc history <CHANNEL> [-n N]` — fetch historical messages backward.
//!
//! Uses an `oldest_msg_id` cursor stored in `meta.history_cursor` so an
//! interrupted backfill can resume from where it left off instead of
//! re-fetching from the newest message every time.

use anyhow::{Context, Result};

use crate::cli::api::{validate_limit, Api};
use crate::cli::commands::Ctx;
use crate::cli::config;
use crate::cli::db::Db;
use crate::cli::output;
use crate::cli::types::ChannelContext;

pub async fn run(ctx: &Ctx, channel: &str, limit: u32) -> Result<()> {
    // Validate limit to prevent excessively long operations
    let limit = validate_limit(limit, 100_000)?;

    let token = config::resolve_token(ctx.token_flag.clone())?;
    let api = Api::new(&token);
    let mut db = Db::open(&ctx.db_path)?;

    let meta = match api.resolve_channel_context(channel).await {
        Ok(m) => m,
        Err(e) => {
            output::warn(&format!(
                "could not resolve metadata for channel {} ({}); rows will lack guild/channel names",
                channel, e
            ));
            ChannelContext::default()
        }
    };

    // Resume from the oldest message we already have (if any), so a
    // re-run continues backward instead of re-walking the most recent N.
    let resume_before = db.history_cursor(channel)?;
    if let Some(id) = &resume_before {
        output::dim(&format!(
            "Resuming history of {} from msg_id < {}",
            channel, id
        ));
    } else {
        output::dim(&format!(
            "Fetching up to {} messages from channel {}",
            limit, channel
        ));
    }

    // Store each page and move the cursor below it before the next request,
    // so a failure or Ctrl+C keeps what was fetched and a re-run resumes.
    let mut inserted = 0;
    let page = api
        .fetch_messages_page(
            channel,
            None,
            resume_before.as_deref(),
            limit,
            &meta,
            |messages| {
                inserted += db.insert_batch(messages)?;
                if let Some(oldest) = messages.first() {
                    db.set_history_cursor(channel, &oldest.msg_id)?;
                }
                Ok(())
            },
        )
        .await
        .with_context(|| {
            format!("stored {inserted} new messages before the failure; re-run to resume")
        })?;
    let total = page.messages.len();

    if ctx.json {
        output::print_json(&serde_json::json!({
            "fetched": total,
            "stored": inserted,
            "channel_id": channel,
            "hit_limit": page.hit_limit,
            "oldest_msg_id": page.oldest_msg_id,
        }));
    } else {
        output::success(&format!("Fetched {}, stored {} new", total, inserted));
        if page.hit_limit {
            output::warn(&format!(
                "hit --limit ({}); re-run `dc history` to continue backward",
                limit
            ));
        }
    }
    Ok(())
}
