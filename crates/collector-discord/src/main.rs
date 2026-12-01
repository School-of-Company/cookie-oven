mod store;

use std::path::PathBuf;
use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use common::{Config, Db, mask_sensitive, parse_kakao};
use serenity::all::{
    Attachment as DiscordAttachment, Client, ConnectionStage, Context, CreateAllowedMentions,
    CreateMessage, EventHandler, GatewayIntents, Message, MessageType, Ready,
    ShardStageUpdateEvent,
};
use serenity::async_trait;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use store::{Approved, AttachmentKind, AttachmentOutcome, Decision, MsgFacts};

struct Handler {
    db: Arc<Mutex<Db>>,
    /// Images are kept here as `<message_id>/<attachment_id>.<ext>`.
    attachments_dir: PathBuf,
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
            has_attachments: !msg.attachments.is_empty(),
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
        // Stored even when the body is empty, so an attachment keeps its author and time.
        let record = to_record(&msg, channel_id.clone(), channel_name.clone());
        match store::save(&self.db, approved, &record) {
            Ok(outcome) => debug!(channel_id, ?outcome, "stored"),
            Err(e) => warn!(channel_id, error = %e, "store failed"),
        }
        if msg.attachments.is_empty() {
            return;
        }
        let mut results = Vec::with_capacity(msg.attachments.len());
        for a in &msg.attachments {
            let outcome = self
                .store_attachment(&msg, a, approved, &channel_name)
                .await;
            results.push((a.filename.as_str(), outcome));
        }
        let reply = CreateMessage::new()
            .content(store::upload_report(&results))
            .reference_message(&msg)
            // File names are user input; never let them ping anyone.
            .allowed_mentions(CreateAllowedMentions::new());
        if let Err(e) = msg.channel_id.send_message(&ctx, reply).await {
            warn!(channel_id, error = %e, "upload reply failed");
        }
    }
}

impl Handler {
    /// Errors are logged with ids only; one bad attachment never stops the others.
    async fn store_attachment(
        &self,
        msg: &Message,
        a: &DiscordAttachment,
        approved: Approved,
        channel_name: &str,
    ) -> AttachmentOutcome {
        let channel_id = msg.channel_id.to_string();
        let attachment_id = a.id.to_string();
        let kind = store::classify(&a.filename, a.content_type.as_deref(), a.size);
        if !matches!(kind, AttachmentKind::Image | AttachmentKind::Text) {
            debug!(channel_id, attachment_id, ?kind, "skip attachment");
            return AttachmentOutcome::Skipped(kind);
        }
        let bytes = match a.download().await {
            // serenity does not check the HTTP status; a size mismatch means an error page.
            Ok(b) if b.len() == a.size as usize => b,
            Ok(_) => {
                warn!(
                    channel_id,
                    attachment_id, "attachment download size mismatch"
                );
                return AttachmentOutcome::Failed;
            }
            Err(e) => {
                warn!(channel_id, attachment_id, error = %e, "attachment download failed");
                return AttachmentOutcome::Failed;
            }
        };

        let mut row = common::Attachment {
            source: store::SOURCE.into(),
            attachment_id: attachment_id.clone(),
            message_external_id: msg.id.to_string(),
            filename: a.filename.clone(),
            content_type: a.content_type.clone(),
            size: i64::from(a.size),
            local_path: None,
            text: None,
        };
        let outcome;
        if kind == AttachmentKind::Image {
            let dir = self.attachments_dir.join(msg.id.to_string());
            let path = dir.join(store::safe_file_name(&attachment_id, &a.filename));
            if let Err(e) =
                std::fs::create_dir_all(&dir).and_then(|()| std::fs::write(&path, &bytes))
            {
                warn!(channel_id, attachment_id, error = %e, "image write failed");
                return AttachmentOutcome::Failed;
            }
            row.local_path = Some(path.display().to_string());
            outcome = AttachmentOutcome::Image;
        } else {
            let raw = String::from_utf8_lossy(&bytes);
            let chat = parse_kakao(&raw);
            if chat.is_empty() {
                row.text = Some(mask_sensitive(&raw));
                outcome = AttachmentOutcome::Text;
            } else {
                outcome = AttachmentOutcome::Kakao { lines: chat.len() };
                let records: Vec<_> = chat
                    .into_iter()
                    .enumerate()
                    .map(|(n, m)| kakao_record(msg, channel_name, n, m))
                    .collect();
                match store::save_many(&self.db, approved, &records) {
                    Ok(new) => info!(
                        channel_id,
                        attachment_id,
                        lines = records.len(),
                        new,
                        "kakao export stored"
                    ),
                    Err(e) => {
                        warn!(channel_id, attachment_id, error = %e, "kakao export store failed");
                        return AttachmentOutcome::Failed;
                    }
                }
            }
        }
        match store::save_attachment(&self.db, approved, &row) {
            Ok(_) => {
                debug!(channel_id, attachment_id, ?kind, "attachment stored");
                outcome
            }
            Err(e) => {
                warn!(channel_id, attachment_id, error = %e, "attachment store failed");
                AttachmentOutcome::Failed
            }
        }
    }
}

/// One KakaoTalk line as a record. `batch_id` is the upload's Discord message id, so overlapping
/// exports stay separate and a later stage can reconcile them.
fn kakao_record(
    upload: &Message,
    channel_name: &str,
    n: usize,
    m: common::KakaoMessage,
) -> common::Message {
    common::Message {
        source: "kakao".into(),
        channel_id: upload.channel_id.to_string(),
        channel_name: channel_name.to_owned(),
        // Exports carry no user id; the display name is all there is.
        author_id: m.author.clone(),
        author_name: m.author,
        ts: m.ts,
        text: mask_sensitive(&m.text),
        url: upload.link(),
        external_id: format!("{}:{n}", upload.id),
        edited_at: None,
        batch_id: Some(upload.id.to_string()),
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
        batch_id: None,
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
    let attachments_dir = config
        .database_path
        .parent()
        .unwrap_or_else(|| std::path::Path::new("."))
        .join("attachments");
    let handler = Handler {
        db: Arc::new(Mutex::new(db)),
        attachments_dir,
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
