//! `/읽기` slash commands. Thin: every rule lives in `common::Db` or `store`.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{
    AuditEntry, ChannelOverview, ChannelStatus, Db, DeleteCheck, DeleteOutcome, StartCheck,
    StopOutcome, UpsertOutcome,
};
use poise::CreateReply;
use poise::serenity_prelude::{
    self as serenity, ButtonStyle, ChannelType, ComponentInteractionCollector, CreateActionRow,
    CreateAllowedMentions, CreateButton, CreateInteractionResponse,
    CreateInteractionResponseMessage, GetMessages, GuildChannel, MessageId,
};
use tracing::{info, warn};

use crate::IngestMode;
use crate::store::{self, SOURCE, lock};

#[derive(Clone)]
pub struct Data {
    pub db: Arc<Mutex<Db>>,
    pub attachments_dir: std::path::PathBuf,
    /// Process start (unix seconds), for `/읽기 점검`.
    pub started_at: i64,
    /// To-do approval (Hub client and project overrides).
    pub todo: Arc<crate::todo::Todo>,
    /// `/질문` model; `None` when LLM env is missing.
    pub ask: Option<Arc<collector_discord::answer::Model>>,
}

pub type Error = anyhow::Error;
pub(crate) type Ctx<'a> = poise::Context<'a, Data, Error>;

const NOTICE: &str = "이 채널은 쿠키 위키 정리를 위해 수집됩니다.";
const CONFIRM_TIMEOUT: Duration = Duration::from_secs(30);

pub fn all() -> Vec<poise::Command<Data, Error>> {
    vec![
        read(),
        crate::talk::talk(),
        crate::talk::ask(),
        crate::talk::help(),
        crate::todo::todo_cmd(),
    ]
}

/// 채널 수집을 관리해요
#[poise::command(
    slash_command,
    rename = "읽기",
    guild_only,
    subcommands("start", "stop", "status", "delete", "backfill", "check", "history"),
    subcommand_required
)]
async fn read(_: Ctx<'_>) -> Result<(), Error> {
    Ok(())
}

/// 이 채널(또는 지정한 채널)의 수집을 시작해요
#[poise::command(slash_command, rename = "시작", guild_only, ephemeral)]
async fn start(
    ctx: Ctx<'_>,
    #[rename = "채널"]
    #[description = "대상 채널 (생략하면 지금 채널)"]
    #[channel_types("Text", "PublicThread", "PrivateThread")]
    channel: Option<GuildChannel>,
    #[rename = "프로젝트"]
    #[description = "프로젝트 이름 (생략하면 채널 카테고리 이름)"]
    project: Option<String>,
) -> Result<(), Error> {
    let Some(target) = target_channel(ctx, channel).await? else {
        return Ok(());
    };
    let id = target.id.to_string();
    let project = match project.as_deref().map(normalize_project) {
        Some(Err(msg)) => return reply(ctx, msg).await,
        Some(Ok(p)) => Some(p),
        None => None,
    };
    let check = lock(&ctx.data().db).check_start(SOURCE, &id)?;
    match check {
        StartCheck::AlreadyCollecting => {
            // Only the project changes; no second notice.
            let text = match &project {
                Some(p) => {
                    lock(&ctx.data().db).set_channel_project(SOURCE, &id, p)?;
                    info!(channel_id = id, "channel project changed");
                    audit(ctx, "프로젝트 변경", Some(&id));
                    format!(
                        "<#{id}>은 이미 수집 중이에요. 프로젝트를 `{}`(으)로 바꿨어요",
                        common::project::canonical(p)
                    )
                }
                None => format!("<#{id}>은 이미 수집 중이에요"),
            };
            return reply(ctx, text).await;
        }
        StartCheck::TalkChannel => return reply(ctx, "질문 방으로 등록된 채널이에요").await,
        StartCheck::Ready => {}
    }
    // The notice must go out first: a channel is never collected without telling its members.
    if let Err(e) = target.id.say(ctx, NOTICE).await {
        warn!(channel_id = id, error = %e, "notice failed; channel not allowed");
        return reply(
            ctx,
            format!("<#{id}>에 공지를 보내지 못해서 수집을 시작하지 않았어요. 봇에게 이 채널의 메시지 보내기 권한이 있는지 확인해 주세요."),
        )
        .await;
    }
    // Default project: the channel's category name, if it has one.
    let project = match project {
        Some(p) => Some(p),
        None => match target.parent_id {
            Some(cat) => cat
                .to_channel(ctx)
                .await
                .ok()
                .and_then(|c| c.guild())
                .and_then(|c| normalize_project(&c.name).ok()),
            None => None,
        },
    };
    lock(&ctx.data().db).allow_channel(
        SOURCE,
        &id,
        &target.name,
        &ctx.author().id.to_string(),
        now(),
        project.as_deref(),
    )?;
    info!(channel_id = id, "channel allowed");
    audit(ctx, "수집 시작", Some(&id));
    let label = project.map_or_else(
        || "없음".to_owned(),
        |p| format!("`{}`", common::project::canonical(&p)),
    );
    reply(ctx, format!("<#{id}> 수집을 시작했어요. 프로젝트: {label}")).await
}

/// 채널 수집을 멈춰요 (저장된 메시지는 그대로 둬요)
#[poise::command(slash_command, rename = "중단", guild_only, ephemeral)]
async fn stop(
    ctx: Ctx<'_>,
    #[rename = "채널"]
    #[description = "대상 채널 (생략하면 지금 채널)"]
    #[channel_types("Text", "PublicThread", "PrivateThread")]
    channel: Option<GuildChannel>,
) -> Result<(), Error> {
    let Some(target) = target_channel(ctx, channel).await? else {
        return Ok(());
    };
    let id = target.id.to_string();
    let outcome = lock(&ctx.data().db).block_channel(SOURCE, &id)?;
    let text = match outcome {
        StopOutcome::Stopped => {
            info!(channel_id = id, "channel blocked");
            audit(ctx, "수집 중단", Some(&id));
            format!("<#{id}> 수집을 중단했어요. 저장된 메시지는 그대로예요.")
        }
        StopOutcome::AlreadyStopped => format!("<#{id}>은 이미 중단된 채널이에요"),
        StopOutcome::NeverAllowed => format!("<#{id}>은 수집한 적이 없는 채널이에요"),
    };
    reply(ctx, text).await
}

/// 수집 중인 채널과 저장 건수를 보여줘요
#[poise::command(slash_command, rename = "상태", guild_only, ephemeral)]
async fn status(ctx: Ctx<'_>) -> Result<(), Error> {
    let rows = lock(&ctx.data().db).channel_overview(SOURCE)?;
    reply(ctx, status_text(&rows)).await
}

/// 중단한 채널의 저장된 메시지를 지워요
#[poise::command(slash_command, rename = "삭제", guild_only, ephemeral)]
async fn delete(
    ctx: Ctx<'_>,
    #[rename = "채널"]
    #[description = "대상 채널 (생략하면 지금 채널)"]
    #[channel_types("Text", "PublicThread", "PrivateThread")]
    channel: Option<GuildChannel>,
) -> Result<(), Error> {
    let Some(target) = target_channel(ctx, channel).await? else {
        return Ok(());
    };
    let id = target.id.to_string();
    let check = lock(&ctx.data().db).check_delete(SOURCE, &id)?;
    let count = match check {
        DeleteCheck::StillCollecting => {
            return reply(
                ctx,
                format!("<#{id}>은 수집 중이에요. 먼저 `/읽기 중단`을 하세요."),
            )
            .await;
        }
        DeleteCheck::NeverAllowed => {
            return reply(ctx, format!("<#{id}>은 수집한 적이 없는 채널이에요")).await;
        }
        DeleteCheck::Ready { messages } => messages,
    };

    let confirm_id = format!("{}-delete-confirm", ctx.id());
    let cancel_id = format!("{}-delete-cancel", ctx.id());
    let buttons = CreateActionRow::Buttons(vec![
        CreateButton::new(&confirm_id)
            .label("삭제")
            .style(ButtonStyle::Danger),
        CreateButton::new(&cancel_id)
            .label("취소")
            .style(ButtonStyle::Secondary),
    ]);
    let handle = ctx
        .send(
            CreateReply::default()
                .content(format!(
                    "<#{id}>과 그 스레드에 저장된 메시지 {count}건과 첨부 기록, 사진 파일을 지울까요? 30초 안에 눌러 주세요."
                ))
                .components(vec![buttons])
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await?;

    let (a, b) = (confirm_id.clone(), cancel_id.clone());
    let press = ComponentInteractionCollector::new(ctx)
        .author_id(ctx.author().id)
        .channel_id(ctx.channel_id())
        .timeout(CONFIRM_TIMEOUT)
        .filter(move |p| p.data.custom_id == a || p.data.custom_id == b)
        .await;
    let Some(press) = press else {
        handle
            .edit(
                ctx,
                CreateReply::default()
                    .content("시간이 지나서 취소했어요")
                    .components(vec![]),
            )
            .await?;
        return Ok(());
    };

    let text = if press.data.custom_id == confirm_id {
        let outcome = lock(&ctx.data().db).delete_blocked_channel(SOURCE, &id)?;
        match outcome {
            DeleteOutcome::Deleted {
                messages,
                attachments,
                local_paths,
            } => {
                let removed = remove_files(&ctx.data().attachments_dir, &local_paths);
                info!(
                    channel_id = id,
                    messages,
                    attachments,
                    files = removed,
                    "channel data deleted"
                );
                audit(ctx, "데이터 삭제", Some(&id));
                format!(
                    "<#{id}>의 메시지 {messages}건, 첨부 기록 {attachments}건, 사진 파일 {removed}개를 지웠어요"
                )
            }
            DeleteOutcome::NotBlocked => format!("<#{id}>이 다시 수집 중이라서 지우지 않았어요"),
        }
    } else {
        "취소했어요".to_owned()
    };
    press
        .create_response(
            ctx,
            CreateInteractionResponse::UpdateMessage(
                CreateInteractionResponseMessage::new()
                    .content(text)
                    .components(vec![]),
            ),
        )
        .await?;
    Ok(())
}

/// 채널의 과거 메시지를 가져와 저장해요
#[poise::command(slash_command, rename = "과거", guild_only, ephemeral)]
async fn backfill(
    ctx: Ctx<'_>,
    #[rename = "건수"]
    #[description = "가져올 메시지 수 (기본 1000, 최대 50000)"]
    #[min = 1]
    #[max = 50000]
    count: Option<u32>,
    #[rename = "채널"]
    #[description = "대상 채널 (생략하면 지금 채널)"]
    #[channel_types("Text", "PublicThread", "PrivateThread")]
    channel: Option<GuildChannel>,
) -> Result<(), Error> {
    let Some(target) = target_channel(ctx, channel).await? else {
        return Ok(());
    };
    let id = target.id.to_string();
    if !store::is_allowed(&ctx.data().db, &id) {
        return reply(
            ctx,
            format!("<#{id}>은 수집 중이 아니에요. 먼저 `/읽기 시작`을 하세요."),
        )
        .await;
    }
    ctx.defer_ephemeral().await?;
    let limit = store::backfill_count(count) as usize;
    let (mut seen, mut new, mut before) = (0usize, 0usize, None::<MessageId>);
    // Newest first, 100 per page; upsert makes a re-run add nothing.
    while seen < limit {
        let page = (limit - seen).min(100) as u8;
        let mut req = GetMessages::new().limit(page);
        if let Some(b) = before {
            req = req.before(b);
        }
        let batch = target.id.messages(ctx, req).await?;
        for m in &batch {
            if ctx
                .data()
                .ingest(ctx.serenity_context(), m, IngestMode::History)
                .await
                == Some(UpsertOutcome::Inserted)
            {
                new += 1;
            }
        }
        seen += batch.len();
        before = batch.iter().map(|m| m.id).min();
        if batch.len() < usize::from(page) {
            break;
        }
    }
    info!(channel_id = id, seen, new, "backfill done");
    audit(ctx, "과거 수집", Some(&id));
    reply(
        ctx,
        format!("<#{id}> 과거 메시지 {seen}건을 확인하고 {new}건을 새로 저장했어요"),
    )
    .await
}

/// The channel a command acts on: the option, else the current channel. A thread resolves
/// to its parent, because threads are collected through their parent. Only text channels.
pub(crate) async fn target_channel(
    ctx: Ctx<'_>,
    given: Option<GuildChannel>,
) -> Result<Option<GuildChannel>, Error> {
    let channel = match given {
        Some(c) => Some(c),
        None => ctx.guild_channel().await,
    };
    let channel = match channel {
        Some(c)
            if matches!(
                c.kind,
                ChannelType::PublicThread | ChannelType::PrivateThread
            ) =>
        {
            match c.parent_id {
                Some(parent) => parent.to_channel(ctx).await.ok().and_then(|c| c.guild()),
                None => None,
            }
        }
        other => other,
    };
    match channel {
        Some(c) if c.kind == ChannelType::Text => Ok(Some(c)),
        Some(_) => {
            reply(ctx, "텍스트 채널(또는 그 스레드)만 지정할 수 있어요").await?;
            Ok(None)
        }
        None => {
            // Almost always: the bot has no View Channel permission there.
            reply(
                ctx,
                "쿠키가 이 채널을 볼 수 없어요. 채널 설정 → 권한에서 쿠키에게 `채널 보기`와 `메시지 기록 보기`를 주세요",
            )
            .await?;
            Ok(None)
        }
    }
}

/// Records a settings change in `audit_log`. A failure is logged; the command still answers.
pub(crate) fn audit(ctx: Ctx<'_>, action: &str, channel_id: Option<&str>) {
    let by = ctx.author().id.to_string();
    if let Err(e) = lock(&ctx.data().db).audit(&by, action, channel_id, now()) {
        warn!(action, error = %e, "audit write failed");
    }
}

/// 봇 가동 시간, DB 크기, Hub 토큰 만료일, 채널별 마지막 메시지 시각을 보여줘요
#[poise::command(slash_command, rename = "점검", guild_only, ephemeral)]
async fn check(ctx: Ctx<'_>) -> Result<(), Error> {
    let (rows, size) = {
        let db = lock(&ctx.data().db);
        (db.channel_overview(SOURCE)?, db.size_bytes()?)
    };
    let mut lines = crate::hub_token::status_lines(&ctx.data().todo.tokens, now());
    lines.push(check_text(ctx.data().started_at, now(), size, &rows));
    reply(ctx, cap(lines.join("\n"))).await
}

pub fn check_text(started: i64, now: i64, size: i64, rows: &[ChannelOverview]) -> String {
    let up = (now - started).max(0);
    let mut out = format!(
        "가동 시간: {}일 {}시간 {}분 (<t:{started}:f>부터)\nDB 크기: {:.1} MB",
        up / 86400,
        up % 86400 / 3600,
        up % 3600 / 60,
        size as f64 / 1_048_576.0
    );
    for r in rows.iter().filter(|r| r.status == ChannelStatus::Allowed) {
        let last = r
            .last_message_at
            .map_or_else(|| "없음".to_owned(), |t| format!("<t:{t}:R>"));
        out.push_str(&format!("\n- <#{}> · 마지막 메시지 {last}", r.channel_id));
    }
    cap(out)
}

/// 최근 수집 설정 변경 20건을 보여줘요
#[poise::command(slash_command, rename = "이력", guild_only, ephemeral)]
async fn history(ctx: Ctx<'_>) -> Result<(), Error> {
    let rows = lock(&ctx.data().db).recent_audit(20)?;
    reply(ctx, history_text(&rows)).await
}

pub fn history_text(rows: &[AuditEntry]) -> String {
    if rows.is_empty() {
        return "기록이 없어요".to_owned();
    }
    let lines: Vec<String> = rows
        .iter()
        .map(|r| {
            let ch = r
                .channel_id
                .as_ref()
                .map_or(String::new(), |c| format!(" <#{c}>"));
            format!("- <t:{}:f> <@{}> {}{ch}", r.at, r.actor_id, r.action)
        })
        .collect();
    cap(lines.join("\n"))
}

/// Discord's limit is 2000 characters.
fn cap(s: String) -> String {
    if s.chars().count() > 1900 {
        s.chars().take(1900).collect::<String>() + "\n…"
    } else {
        s
    }
}

pub(crate) async fn reply(ctx: Ctx<'_>, text: impl Into<String>) -> Result<(), Error> {
    ctx.send(
        CreateReply::default()
            .content(text)
            .allowed_mentions(CreateAllowedMentions::new()),
    )
    .await?;
    Ok(())
}

/// Removes image files, only under `dir`. Returns how many were removed.
pub(crate) fn remove_files(dir: &Path, paths: &[String]) -> usize {
    let mut removed = 0;
    for p in paths.iter().map(Path::new) {
        if !p.starts_with(dir) {
            warn!("attachment path outside attachments dir; not removed");
            continue;
        }
        if std::fs::remove_file(p).is_ok() {
            removed += 1;
            // The per-message folder is removed once it is empty; an error means it is not.
            if let Some(parent) = p.parent() {
                let _ = std::fs::remove_dir(parent);
            }
        }
    }
    removed
}

/// Trimmed project name, 1 to 64 characters. Backticks are dropped so replies stay readable.
pub fn normalize_project(raw: &str) -> Result<String, &'static str> {
    let p: String = raw.trim().chars().filter(|c| *c != '`').collect();
    match p.chars().count() {
        0 => Err("프로젝트 이름이 비어 있어요"),
        1..=64 => Ok(p),
        _ => Err("프로젝트 이름은 64자까지예요"),
    }
}

pub fn status_text(rows: &[ChannelOverview]) -> String {
    let line = |r: &ChannelOverview| {
        let mut s = format!("- <#{}> · {}건", r.channel_id, r.messages);
        if let Some(p) = &r.project {
            s.push_str(&format!(" · `{p}`"));
        }
        if let Some(by) = &r.allowed_by {
            s.push_str(&format!(" · <@{by}>"));
        }
        if let Some(at) = r.allowed_at {
            s.push_str(&format!(" · <t:{at}:f>"));
        }
        s
    };
    let (on, off): (Vec<_>, Vec<_>) = rows
        .iter()
        .partition(|r| r.status == ChannelStatus::Allowed);
    if on.is_empty() && off.is_empty() {
        return "수집 중인 채널이 없어요".to_owned();
    }
    let mut out = String::new();
    for (title, group) in [("**수집 중**", &on), ("**중단됨**", &off)] {
        if group.is_empty() {
            continue;
        }
        out.push_str(title);
        for r in group.iter() {
            out.push('\n');
            out.push_str(&line(r));
        }
        out.push('\n');
    }
    cap(out.trim_end().to_owned())
}

pub(crate) fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

/// Registers commands once at startup: one guild when `dev_guild` is set (instant), else global.
pub async fn register(
    ctx: &serenity::Context,
    commands: &[poise::Command<Data, Error>],
    dev_guild: Option<u64>,
) {
    let subcommands: usize = commands.iter().map(|c| c.subcommands.len()).sum();
    let (mode, result) = match dev_guild {
        Some(g) => (
            "guild",
            poise::builtins::register_in_guild(ctx, commands, serenity::GuildId::new(g)).await,
        ),
        None => (
            "global",
            poise::builtins::register_globally(ctx, commands).await,
        ),
    };
    match result {
        Ok(()) => info!(
            mode,
            commands = commands.len(),
            subcommands,
            "commands registered"
        ),
        Err(e) => warn!(mode, error = %e, "command registration failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_text_groups_and_has_no_bodies() {
        let row = |id: &str, status, n| ChannelOverview {
            channel_id: id.into(),
            status,
            allowed_by: Some("7".into()),
            allowed_at: Some(1_700_000_000),
            project: None,
            messages: n,
            last_message_at: None,
        };
        let text = status_text(&[
            row("100", ChannelStatus::Allowed, 12),
            row("200", ChannelStatus::Blocked, 3),
        ]);
        assert_eq!(
            text,
            "**수집 중**\n- <#100> · 12건 · <@7> · <t:1700000000:f>\n**중단됨**\n- <#200> · 3건 · <@7> · <t:1700000000:f>"
        );
        assert_eq!(status_text(&[]), "수집 중인 채널이 없어요");
        let with_project = ChannelOverview {
            project: Some("gwangsan".into()),
            ..row("100", ChannelStatus::Allowed, 1)
        };
        assert!(status_text(&[with_project]).contains("<#100> · 1건 · `gwangsan`"));
    }

    #[test]
    fn check_and_history_texts() {
        let row = ChannelOverview {
            channel_id: "100".into(),
            status: ChannelStatus::Allowed,
            allowed_by: None,
            allowed_at: None,
            project: None,
            messages: 1,
            last_message_at: Some(500),
        };
        let t = check_text(0, 90_061, 2_097_152, &[row]);
        assert!(t.starts_with("가동 시간: 1일 1시간 1분"));
        assert!(t.contains("DB 크기: 2.0 MB") && t.contains("<#100> · 마지막 메시지 <t:500:R>"));
        let h = history_text(&[AuditEntry {
            at: 9,
            actor_id: "7".into(),
            action: "수집 중단".into(),
            channel_id: Some("100".into()),
        }]);
        assert_eq!(h, "- <t:9:f> <@7> 수집 중단 <#100>");
        assert_eq!(history_text(&[]), "기록이 없어요");
    }

    #[test]
    fn project_names_are_trimmed_and_bounded() {
        assert_eq!(normalize_project("  광산 "), Ok("광산".to_owned()));
        assert_eq!(normalize_project("a`b"), Ok("ab".to_owned()));
        assert!(normalize_project("   ").is_err());
        assert!(normalize_project(&"가".repeat(65)).is_err());
    }
}
