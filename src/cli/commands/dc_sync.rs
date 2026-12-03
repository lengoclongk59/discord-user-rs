//! `discord dc sync <CHANNEL_ID> [-n N]` — incremental sync of one channel.
//!
//! Resolves the channel's parent guild + names via the API before insert so
//! that name-keyed query commands (`search -c`, `recent -c`) work even when
//! `dc sync-all` was never run.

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

    // Resolve channel + parent guild metadata so rows include names.
    // Failure here used to be silently swallowed via `unwrap_or_default`,
    // which produced rows with empty guild/channel names that confused
    // every subsequent name-keyed query. Now we warn and continue with a
    // bare context — the caller still gets messages, just without names.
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

    let last = db.last_msg_id(channel)?;
    if let Some(id) = &last {
        output::dim(&format!("Syncing channel {} from msg_id > {}", channel, id));
    } else {
        output::dim(&format!("Initial sync of channel {}", channel));
    }

    // Store each page before the next request, so a failure keeps the pages
    // fetched before it.
    let mut inserted = 0;
    let page = api
        .fetch_messages_page(channel, last.as_deref(), None, limit, &meta, |messages| {
            inserted += db.insert_batch(messages)?;
            Ok(())
        })
        .await
        .with_context(|| format!("stored {inserted} new messages before the failure"))?;
    let total = page.messages.len();
    output::success(&format!("Fetched {}, stored {} new", total, inserted));
    if page.hit_limit {
        output::warn(&format!(
            "hit --limit ({}); more new messages may exist — re-run sync to continue",
            limit
        ));
    }
    Ok(())
}
