mod commands;
mod hub_token;
mod store;
mod talk;
mod todo;
mod todo_change;

use std::process::ExitCode;
use std::sync::{Arc, Mutex};

use common::{Config, Db, UpsertOutcome, mask_sensitive, parse_kakao};
use serenity::all::{
    Attachment as DiscordAttachment, Channel, ChannelId, ChannelType, Client, ConnectionStage,
    Context, CreateAllowedMentions, CreateMessage, EventHandler, GatewayIntents, GetMessages,
    GuildId, Interaction, Message, MessageId, MessageType, MessageUpdateEvent, Ready,
    ShardStageUpdateEvent,
};
use serenity::async_trait;
use tracing::{debug, error, info, warn};
use tracing_subscriber::EnvFilter;

use collector_discord::answer;
use store::{AllowTarget, Approved, AttachmentKind, AttachmentOutcome, Decision, MsgFacts};

use commands::Data;

/// How a message reached the collector.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum IngestMode {
    /// Gateway MESSAGE_CREATE: store, keep attachments, reply with the upload report.
    Live,
    /// Backfill or restart catch-up: store and keep attachments of new rows; no reply.
    History,
    /// MESSAGE_UPDATE: update the text only.
    Edit,
}

/// Messages fetched per catch-up run and channel, so a long outage cannot flood the bot.
const CATCH_UP_MAX: usize = 5000;

#[async_trait]
impl EventHandler for Data {
    async fn ready(&self, ctx: Context, ready: Ready) {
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
        // Ready also fires on a new session after a long disconnect; catch-up is idempotent.
        let me = self.clone();
        todo::start(&me, &ctx);
        tokio::spawn(async move { me.catch_up(&ctx).await });
    }

    async fn interaction_create(&self, ctx: Context, interaction: Interaction) {
        // Slash commands go to poise; only to-do buttons are handled here.
        if let Interaction::Component(c) = interaction
            && !todo::on_click(self, &ctx, &c).await
        {
            todo_change::on_click(self, &ctx, &c).await;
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
        self.ingest(&ctx, &msg, IngestMode::Live).await;
    }

    async fn message_update(
        &self,
        ctx: Context,
        _old: Option<Message>,
        _new: Option<Message>,
        event: MessageUpdateEvent,
    ) {
        // Embed-only updates carry no edit time; the text did not change.
        if event.edited_timestamp.is_none() {
            return;
        }
        // The event may hold only changed fields; fetch the whole message again.
        match event.channel_id.message(&ctx, event.id).await {
            Ok(msg) => {
                self.ingest(&ctx, &msg, IngestMode::Edit).await;
            }
            Err(e) => {
                debug!(channel_id = %event.channel_id, error = %e, "edited message fetch failed")
            }
        }
    }

    async fn message_delete(
        &self,
        ctx: Context,
        channel_id: ChannelId,
        deleted_message_id: MessageId,
        guild_id: Option<GuildId>,
    ) {
        if guild_id.is_some() {
            self.delete(&ctx, channel_id, &[deleted_message_id]).await;
        }
    }

    async fn message_delete_bulk(
        &self,
        ctx: Context,
        channel_id: ChannelId,
        ids: Vec<MessageId>,
        guild_id: Option<GuildId>,
    ) {
        if guild_id.is_some() {
            self.delete(&ctx, channel_id, &ids).await;
        }
    }
}

/// Where a message lives: thread or channel, its parent and name. Lookup failure is `known: false`.
struct Place {
    known: bool,
    thread: bool,
    parent: Option<String>,
    name: String,
}

impl Place {
    /// Cache first, HTTP on a miss; done before taking the DB lock.
    async fn of(ctx: &Context, channel: ChannelId) -> Self {
        match channel.to_channel(ctx).await {
            Ok(Channel::Guild(gc)) => Self {
                known: true,
                thread: is_thread(gc.kind),
                parent: gc.parent_id.map(|p| p.to_string()),
                name: gc.name,
            },
            Ok(_) | Err(_) => Self {
                known: false,
                thread: false,
                parent: None,
                name: channel.to_string(),
            },
        }
    }

    fn target<'a>(&'a self, channel_id: &'a str) -> AllowTarget<'a> {
        match (self.known, self.thread) {
            (false, _) => AllowTarget::Unknown,
            (true, true) => AllowTarget::Thread {
                parent: self.parent.as_deref(),
            },
            (true, false) => AllowTarget::Channel(channel_id),
        }
    }

    fn parent(&self) -> Option<&str> {
        self.parent.as_deref().filter(|_| self.thread)
    }
}

impl Data {
    /// Runs one message through the collection rules and stores it. Returns the upsert outcome,
    /// or `None` when the message was skipped or the write failed.
    pub(crate) async fn ingest(
        &self,
        ctx: &Context,
        msg: &Message,
        mode: IngestMode,
    ) -> Option<UpsertOutcome> {
        let facts = MsgFacts {
            author_is_bot: msg.author.bot,
            is_user_content: matches!(msg.kind, MessageType::Regular | MessageType::InlineReply),
            has_text: !msg.content.trim().is_empty(),
            has_attachments: !msg.attachments.is_empty(),
            in_guild: msg.guild_id.is_some(),
        };
        if store::precheck(&facts).is_some() {
            return None;
        }
        let channel_id = msg.channel_id.to_string();
        let place = Place::of(ctx, msg.channel_id).await;
        let approved = match store::decide(&facts, place.target(&channel_id), |id| {
            store::is_allowed(&self.db, id)
        }) {
            Decision::Store(approved) => approved,
            Decision::Skip(reason) => {
                debug!(channel_id, ?reason, "skip");
                return None;
            }
        };

        // Stored even when the body is empty, so an attachment keeps its author and time.
        let record = to_record(msg, channel_id.clone(), place.name.clone(), place.parent());
        let outcome = match store::save(&self.db, approved, &record) {
            Ok(outcome) => {
                debug!(channel_id, ?outcome, "stored");
                outcome
            }
            Err(e) => {
                warn!(channel_id, error = %e, "store failed");
                return None;
            }
        };
        // shortcut: threads keep no cursor, so restart catch-up covers channels only; add a
        // per-thread cursor if threads carry real discussion.
        if !place.thread {
            store::advance_cursor(&self.db, approved, &channel_id, &record.external_id);
        }
        let attachments_done = mode == IngestMode::Edit
            || (mode == IngestMode::History && outcome == UpsertOutcome::Unchanged);
        if msg.attachments.is_empty() || attachments_done {
            return Some(outcome);
        }
        let mut results = Vec::with_capacity(msg.attachments.len());
        for a in &msg.attachments {
            let r = self
                .store_attachment(msg, a, approved, &place.name, place.parent())
                .await;
            results.push((a.filename.as_str(), r));
        }
        if mode == IngestMode::Live {
            let reply = CreateMessage::new()
                .content(store::upload_report(&results))
                .reference_message(msg)
                // File names are user input; never let them ping anyone.
                .allowed_mentions(CreateAllowedMentions::new());
            if let Err(e) = msg.channel_id.send_message(ctx, reply).await {
                warn!(channel_id, error = %e, "upload reply failed");
            }
        }
        Some(outcome)
    }

    /// Delete events: tombstone the messages and remove their images, only in collecting
    /// channels. Nothing is written for other channels.
    async fn delete(&self, ctx: &Context, channel: ChannelId, ids: &[MessageId]) {
        let channel_id = channel.to_string();
        let place = Place::of(ctx, channel).await;
        let Decision::Store(approved) = store::decide_channel(place.target(&channel_id), |id| {
            store::is_allowed(&self.db, id)
        }) else {
            return;
        };
        for id in ids {
            match store::remove(&self.db, approved, &channel_id, &id.to_string()) {
                Ok(paths) => {
                    let files = commands::remove_files(&self.attachments_dir, &paths);
                    debug!(channel_id, files, "message deleted");
                }
                Err(e) => warn!(channel_id, error = %e, "delete failed"),
            }
        }
    }

    /// Restart catch-up: for each collecting channel, fetch what came after its cursor.
    async fn catch_up(&self, ctx: &Context) {
        let cursors = match store::collecting_cursors(&self.db) {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "catch-up: cursor read failed");
                return;
            }
        };
        for (channel_id, cursor) in cursors {
            let (Ok(ch), Ok(mut after)) = (channel_id.parse::<u64>(), cursor.parse::<u64>()) else {
                continue;
            };
            let channel = ChannelId::new(ch);
            let (mut seen, mut new) = (0usize, 0usize);
            loop {
                let req = GetMessages::new().after(MessageId::new(after)).limit(100);
                let mut batch = match channel.messages(ctx, req).await {
                    Ok(b) => b,
                    Err(e) => {
                        warn!(channel_id, error = %e, "catch-up fetch failed");
                        break;
                    }
                };
                batch.sort_by_key(|m| m.id);
                for m in &batch {
                    if self.ingest(ctx, m, IngestMode::History).await
                        == Some(UpsertOutcome::Inserted)
                    {
                        new += 1;
                    }
                }
                seen += batch.len();
                let Some(last) = batch.last() else { break };
                after = last.id.get();
                if batch.len() < 100 || seen >= CATCH_UP_MAX {
                    break;
                }
            }
            info!(channel_id, seen, new, "catch-up done");
        }
    }

    /// Errors are logged with ids only; one bad attachment never stops the others.
    async fn store_attachment(
        &self,
        msg: &Message,
        a: &DiscordAttachment,
        approved: Approved,
        channel_name: &str,
        parent: Option<&str>,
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
                    .map(|(n, m)| kakao_record(msg, channel_name, parent, n, m))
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
    parent: Option<&str>,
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
        parent_channel_id: parent.map(str::to_owned),
    }
}

/// The only place a Discord message becomes a record; the body goes in masked.
fn to_record(
    msg: &Message,
    channel_id: String,
    channel_name: String,
    parent: Option<&str>,
) -> common::Message {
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
        parent_channel_id: parent.map(str::to_owned),
    }
}

fn is_thread(kind: ChannelType) -> bool {
    matches!(
        kind,
        ChannelType::PublicThread | ChannelType::PrivateThread | ChannelType::NewsThread
    )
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
    let data = Data {
        db: Arc::new(Mutex::new(db)),
        attachments_dir,
        todo: todo::Todo::from_env(),
        ask: {
            answer::warn_wiki_dir();
            answer::from_env().map(Arc::new)
        },
        started_at: commands::now(),
    };
    let handler = data.clone();
    let dev_guild = config.dev_guild_id;
    let framework = poise::Framework::builder()
        .options(poise::FrameworkOptions {
            commands: commands::all(),
            ..Default::default()
        })
        .setup(move |ctx, _ready, framework| {
            Box::pin(async move {
                // A registration failure is logged; collection keeps working without commands.
                commands::register(ctx, &framework.options().commands, dev_guild).await;
                Ok(data)
            })
        })
        .build();
    let mut client = match Client::builder(&config.discord_token, intents)
        .framework(framework)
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
