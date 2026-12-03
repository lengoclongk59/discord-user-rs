//! `discord purge <CHANNEL>` — delete stored messages for a channel.

use anyhow::Result;

use crate::cli::args::PurgeArgs;
use crate::cli::commands::resolve;
use crate::cli::commands::Ctx;
use crate::cli::db::Db;
use crate::cli::output;

pub fn run(ctx: &Ctx, args: PurgeArgs) -> Result<()> {
    let db = Db::open(&ctx.db_path)?;

    let channel_id = resolve::resolve_channel_required(&db, &args.channel)?;

    let count = db.count_channel(&channel_id)?;
    if count > 0 && !args.yes {
        output::confirm(&format!(
            "Delete {} messages for channel {}?",
            count, channel_id
        ))?;
    }

    // Runs with no messages too: it clears a `dc history` cursor that a
    // purge by an older release left behind.
    let deleted = db.purge(&channel_id)?;
    if deleted == 0 {
        output::dim(&format!(
            "No messages for channel {} in the local archive.",
            channel_id
        ));
        return Ok(());
    }

    if ctx.json {
        output::print_json(&serde_json::json!({
            "deleted": deleted,
            "channel_id": channel_id,
        }));
    } else {
        output::success(&format!(
            "Deleted {} messages for channel {}",
            deleted, channel_id
        ));
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn purging_an_empty_channel_clears_its_history_cursor() {
        let tmp = tempfile::tempdir().unwrap();
        let ctx = Ctx {
            token_flag: None,
            db_path: tmp.path().join("archive.db"),
            json: false,
        };
        Db::open(&ctx.db_path)
            .unwrap()
            .set_history_cursor("123", "100")
            .unwrap();
        let args = PurgeArgs {
            channel: "123".into(),
            yes: false,
        };
        run(&ctx, args).expect("nothing to confirm without messages");
        let db = Db::open(&ctx.db_path).unwrap();
        assert_eq!(db.history_cursor("123").unwrap(), None);
    }
}
