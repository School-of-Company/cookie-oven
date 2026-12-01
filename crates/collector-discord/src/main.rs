mod store;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use common::{Config, Db, mask_sensitive};
use serenity::all::{
    Client, ConnectionStage, Context, EventHandler, GatewayIntents, Message, MessageType, Ready,
    ShardStageUpdateEvent,
};
use serenity::async_trait;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use store::{Decision, MsgFacts};

struct Handler {
    db: Arc<Mutex<Db>>,
}

#[async_trait]
impl EventHandler for Handler {
    async fn ready(&self, _ctx: Context, ready: Ready) {
        let allowed = store::allowed_channel_count(&self.db);
        match allowed {
            Ok(n) => info!(
                bot = %ready.user.name,
                guilds = ready.guilds.len(),
                allowed_channels = n,
                "ready"
            ),
            Err(e) => {
                warn!(bot = %ready.user.name, guilds = ready.guilds.len(), error = %e, "ready; allowed channel count failed")
            }
        }
    }

    async fn shard_stage_update(&self, _ctx: Context, event: ShardStageUpdateEvent) {
        // serenity reconnects on its own; log only the two edges a person cares about.
        match event.new {
            ConnectionStage::Disconnected => info!(shard = %event.shard_id, "gateway disconnected"),
            ConnectionStage::Connected => info!(shard = %event.shard_id, "gateway connected"),
            _ => {}
        }
    }

    async fn message(&self, ctx: Context, msg: Message) {
        let channel_id = msg.channel_id.to_string();
        let facts = MsgFacts {
            author_is_bot: msg.author.bot,
            is_user_content: matches!(msg.kind, MessageType::Regular | MessageType::InlineReply),
            has_text: !msg.content.trim().is_empty(),
            in_guild: msg.guild_id.is_some(),
            channel_id: &channel_id,
        };
        let approved = match store::decide(&facts, |id| store::is_allowed(&self.db, id)) {
            Decision::Store(approved) => approved,
            Decision::Skip(store::SkipReason::NotAllowed) => {
                debug!(channel_id, "skip: channel not allowed");
                return;
            }
            Decision::Skip(_) => return,
        };

        // Network call: done before taking the DB lock.
        let channel_name = msg
            .channel_id
            .name(&ctx)
            .await
            .unwrap_or_else(|_| channel_id.clone());
        let record = to_record(&msg, channel_id, channel_name);
        match store::save(&self.db, approved, &record) {
            Ok(outcome) => debug!(channel_id = %record.channel_id, ?outcome, "stored"),
            Err(e) => warn!(channel_id = %record.channel_id, error = %e, "store failed"),
        }
    }
}

/// The only place a Discord message becomes a record; the body goes in masked.
fn to_record(msg: &Message, channel_id: String, channel_name: String) -> common::Message {
    common::Message {
        source: store::SOURCE.into(),
        channel_id,
        channel_name,
        author_id: msg.author.id.to_string(),
        author_name: msg
            .author
            .global_name
            .clone()
            .unwrap_or_else(|| msg.author.name.clone()),
        ts: msg.timestamp.unix_timestamp(),
        text: mask_sensitive(&msg.content),
        url: msg.link(),
        external_id: msg.id.to_string(),
        edited_at: msg.edited_timestamp.map(|t| t.unix_timestamp()),
    }
}

#[tokio::main]
async fn main() -> ExitCode {
    tracing_subscriber::fmt()
        .with_env_filter(EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()))
        .init();

    let config = match Config::load() {
        Ok(c) => c,
        Err(e) => {
            // ConfigError names the key, never the token value.
            error!("config error: {e}");
            return ExitCode::FAILURE;
        }
    };
    let db = match Db::open(&config.database_path) {
        Ok(db) => db,
        Err(e) => {
            error!(path = %config.database_path.display(), "database open failed: {e:#}");
            return ExitCode::FAILURE;
        }
    };

    let intents =
        GatewayIntents::GUILDS | GatewayIntents::GUILD_MESSAGES | GatewayIntents::MESSAGE_CONTENT;
    let handler = Handler {
        db: Arc::new(Mutex::new(db)),
    };
    let mut client = match Client::builder(&config.discord_token, intents)
        .event_handler(handler)
        .await
    {
        Ok(c) => c,
        Err(e) => {
            error!("client build failed: {e}");
            return ExitCode::FAILURE;
        }
    };

    // shutdown_all returns early when no shard has started yet, and then client.start() never
    // returns. Racing the two makes a signal during startup still end the process.
    let shards = client.shard_manager.clone();
    let result = tokio::select! {
        r = client.start() => r,
        () = wait_for_shutdown() => {
            info!("shutdown signal received; closing gateway");
            shards.shutdown_all().await;
            Ok(())
        }
    };
    if let Err(e) = result {
        error!("client stopped with error: {e}");
        return ExitCode::FAILURE;
    }
    info!("stopped");
    ExitCode::SUCCESS
}

// shortcut: unix only (SIGTERM); add a ctrl_c-only branch if the bot ever runs on Windows.
async fn wait_for_shutdown() {
    use tokio::signal::unix::{SignalKind, signal};
    let mut term = match signal(SignalKind::terminate()) {
        Ok(s) => s,
        Err(e) => {
            warn!("SIGTERM handler unavailable: {e}");
            let _ = tokio::signal::ctrl_c().await;
            return;
        }
    };
    tokio::select! {
        _ = term.recv() => {}
        _ = tokio::signal::ctrl_c() => {}
    }
}
