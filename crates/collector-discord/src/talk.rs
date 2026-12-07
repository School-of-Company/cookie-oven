//! Talk rooms and `/질문`. A talk room is registered with `purpose = 'talk'` and is never
//! collected. Questions and answers are never stored; only a per-user daily count is.

use poise::CreateReply;
use poise::serenity_prelude::{
    AutoArchiveDuration, ChannelType, CreateAllowedMentions, CreateEmbed, CreateMessage,
    CreateThread, GuildChannel,
};
use tracing::{info, warn};

use common::TalkOutcome;

use crate::commands::{Ctx, Error, now, reply, target_channel};
use crate::store::{SOURCE, lock};

// shortcut: fixed daily limit per user; move to Config when the LLM budget (#27) sets one.
pub const ASK_DAILY_LIMIT: u32 = 20;

/// 질문 방을 관리해요
#[poise::command(
    slash_command,
    rename = "대화",
    guild_only,
    subcommands("register", "unregister", "list"),
    subcommand_required
)]
pub async fn talk(_: Ctx<'_>) -> Result<(), Error> {
    Ok(())
}

/// 이 채널(또는 지정한 채널)을 질문 방으로 등록해요
#[poise::command(slash_command, rename = "등록", guild_only, ephemeral)]
async fn register(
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
    let outcome = lock(&ctx.data().db).register_talk(
        SOURCE,
        &id,
        &target.name,
        &ctx.author().id.to_string(),
        now(),
    )?;
    let text = match outcome {
        TalkOutcome::Registered => {
            info!(channel_id = id, "talk room registered");
            crate::commands::audit(ctx, "대화 방 등록", Some(&id));
            // Tells everyone in the room how to use it.
            let notice = CreateMessage::new()
                .embed(TALK_ROOM_GUIDE.embed())
                .allowed_mentions(CreateAllowedMentions::new());
            if let Err(e) = target.id.send_message(ctx, notice).await {
                warn!(channel_id = id, error = %e, "talk room notice failed");
            }
            format!("<#{id}>을 질문 방으로 등록했어요. 이 채널의 메시지는 수집하지 않아요.")
        }
        TalkOutcome::AlreadyTalk => format!("<#{id}>은 이미 질문 방이에요"),
        TalkOutcome::CollectChannel => format!(
            "<#{id}>은 위키용으로 수집 중인 채널이라 질문 방이 될 수 없어요.\n\
             새 채널(예: `질문방`)을 만들고 거기서 `/대화 등록`을 해 주세요."
        ),
    };
    reply(ctx, text).await
}

/// 질문 방 등록을 해제해요
#[poise::command(slash_command, rename = "해제", guild_only, ephemeral)]
async fn unregister(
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
    let removed = lock(&ctx.data().db).unregister_talk(SOURCE, &id)?;
    let text = if removed {
        info!(channel_id = id, "talk room unregistered");
        crate::commands::audit(ctx, "대화 방 해제", Some(&id));
        format!("<#{id}> 질문 방 등록을 해제했어요")
    } else {
        format!("<#{id}>은 질문 방이 아니에요")
    };
    reply(ctx, text).await
}

/// 등록된 질문 방을 보여줘요
#[poise::command(slash_command, rename = "목록", guild_only, ephemeral)]
async fn list(ctx: Ctx<'_>) -> Result<(), Error> {
    let rooms = lock(&ctx.data().db).talk_channels(SOURCE)?;
    let text = if rooms.is_empty() {
        "등록된 질문 방이 없어요".to_owned()
    } else {
        let mut out = String::from("**질문 방**");
        for r in &rooms {
            out.push_str(&format!("\n- <#{}>", r.channel_id));
            if let Some(by) = &r.registered_by {
                out.push_str(&format!(" · <@{by}>"));
            }
            if let Some(at) = r.registered_at {
                out.push_str(&format!(" · <t:{at}:f>"));
            }
        }
        out
    };
    reply(ctx, text).await
}

/// 위키를 근거로 질문에 답해요 (질문 방에서만)
#[poise::command(slash_command, rename = "질문", guild_only)]
pub async fn ask(
    ctx: Ctx<'_>,
    #[rename = "내용"]
    #[description = "질문 내용"]
    #[max_length = 1000]
    question: String,
) -> Result<(), Error> {
    let channel_id = ctx.channel_id().to_string();
    // A thread inside a talk room counts as the room.
    let room = match ctx.guild_channel().await {
        Some(c)
            if matches!(
                c.kind,
                ChannelType::PublicThread | ChannelType::PrivateThread
            ) =>
        {
            c.parent_id.map(|p| p.to_string())
        }
        Some(c) => Some(c.id.to_string()),
        None => None,
    };
    let in_talk_room = match &room {
        Some(r) => lock(&ctx.data().db).is_talk(SOURCE, r)?,
        None => false,
    };
    if !in_talk_room {
        let rooms: Vec<String> = lock(&ctx.data().db)
            .talk_channels(SOURCE)?
            .into_iter()
            .map(|r| r.channel_id)
            .collect();
        return private(ctx, wrong_room_text(&rooms)).await;
    }
    let allowed = lock(&ctx.data().db).take_ask_quota(
        &ctx.author().id.to_string(),
        kst_day(now()),
        ASK_DAILY_LIMIT,
    )?;
    if !allowed {
        return private(
            ctx,
            format!("오늘 질문 한도({ASK_DAILY_LIMIT}회)를 다 썼어요. 내일 다시 질문해 주세요."),
        )
        .await;
    }

    // Answers the interaction within 3 seconds with Discord's "thinking" state.
    ctx.defer().await?;
    let handle = ctx
        .send(
            CreateReply::default()
                .content(question_post(ctx.author().id.get(), &question))
                .allowed_mentions(CreateAllowedMentions::new()),
        )
        .await?;
    let anchor = handle.message().await?.id;
    let thread = ctx
        .channel_id()
        .create_thread_from_message(
            ctx,
            anchor,
            CreateThread::new(thread_name(&question))
                .auto_archive_duration(AutoArchiveDuration::OneDay),
        )
        .await;
    let thread = match thread {
        Ok(t) => t,
        Err(e) => {
            warn!(channel_id, error = %e, "ask thread create failed");
            handle
                .edit(
                    ctx,
                    CreateReply::default().content(
                        "스레드를 만들지 못했어요. 봇의 스레드 만들기 권한을 확인해 주세요.",
                    ),
                )
                .await?;
            return Ok(());
        }
    };
    let answer = CreateMessage::new()
        .content(answer(&question))
        .allowed_mentions(CreateAllowedMentions::new());
    if let Err(e) = thread.id.send_message(ctx, answer).await {
        warn!(channel_id, error = %e, "ask answer send failed");
    }
    info!(channel_id, thread_id = %thread.id, "question answered");
    Ok(())
}

async fn private(ctx: Ctx<'_>, text: impl Into<String>) -> Result<(), Error> {
    ctx.send(
        CreateReply::default()
            .content(text)
            .ephemeral(true)
            .allowed_mentions(CreateAllowedMentions::new()),
    )
    .await?;
    Ok(())
}

// shortcut: stub until the answer module (#35) exists; then call it here and keep the
// "no source, say so" rule from #35.
fn answer(_question: &str) -> String {
    "아직 답변 모듈이 준비되지 않았어요(#35). 위키 기반 답변은 곧 연결돼요. 질문 내용은 저장하지 않았어요."
        .to_owned()
}

/// A short guide card: a title, a one-line description and `(heading, body)` fields.
pub struct Guide {
    pub title: &'static str,
    pub description: &'static str,
    pub fields: &'static [(&'static str, &'static str)],
}

impl Guide {
    fn embed(&self) -> CreateEmbed {
        self.fields.iter().fold(
            CreateEmbed::new()
                .title(self.title)
                .description(self.description)
                .colour(0xC8_8A_4A),
            |e, (name, value)| e.field(*name, *value, false),
        )
    }
}

/// Posted in a channel when it becomes a talk room, so members learn how to ask.
pub const TALK_ROOM_GUIDE: Guide = Guide {
    title: "🍪 질문 방",
    description: "쿠키 위키를 근거로 답해 드려요.",
    fields: &[
        ("질문하기", "`/질문` 입력 → **내용**에 질문 → Enter"),
        ("답은 어디에?", "질문 아래 **스레드**에 달려요"),
        (
            "알아 두기",
            "질문과 답은 저장하지 않아요\n한 사람당 하루 20번",
        ),
    ],
};

/// Shown by `/도움말`, only to the caller.
pub const HELP_GUIDE: Guide = Guide {
    title: "🍪 쿠키 사용법",
    description: "필요한 명령어는 대부분 `/질문` 하나예요.",
    fields: &[
        (
            "❓ 질문하기 · 누구나",
            "질문 방에서 `/질문`\n질문 방을 모르면 아무 데서나 `/질문` → 링크를 알려 드려요",
        ),
        (
            "🛠 질문 방 만들기 · 운영진, 한 번만",
            "새 텍스트 채널 → 그 채널에서 `/대화 등록`\n수집 중인 채널은 질문 방이 될 수 없어요",
        ),
        (
            "📥 대화 수집 · 운영진",
            "`/읽기 시작` · `/읽기 중단` · `/읽기 상태` · `/읽기 점검` · `/읽기 이력`",
        ),
        (
            "✅ 투두 승인 · 운영진, 한 번만",
            "비공개 채널 → 그 채널에서 `/투두 등록`\n후보가 올라오면 승인/거절 버튼을 눌러요",
        ),
    ],
};

/// Reply to `/질문` outside a talk room: where to go instead.
pub fn wrong_room_text(rooms: &[String]) -> String {
    match rooms {
        [] => {
            "아직 질문 방이 없어요.\n운영진에게 만들어 달라고 해 주세요. 방법은 `/도움말`에 있어요."
                .to_owned()
        }
        [one] => format!("<#{one}>에서 `/질문`을 써 주세요."),
        many => format!(
            "질문 방에서 `/질문`을 써 주세요 → {}",
            many.iter()
                .map(|r| format!("<#{r}>"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
    }
}

/// 쿠키 봇 사용법을 알려줘요
#[poise::command(slash_command, rename = "도움말", ephemeral)]
pub async fn help(ctx: Ctx<'_>) -> Result<(), Error> {
    ctx.send(
        CreateReply::default()
            .embed(HELP_GUIDE.embed())
            .ephemeral(true),
    )
    .await?;
    Ok(())
}

/// The public post the thread hangs on: who asked and the question, quoted, so everyone in the
/// room sees it. Mentions are disabled on send, so `<@id>` shows the name without a ping.
pub fn question_post(author_id: u64, question: &str) -> String {
    let quoted: Vec<String> = question.trim().lines().map(|l| format!("> {l}")).collect();
    format!(
        "<@{author_id}>님의 질문\n{}\n\n아래 스레드에서 답할게요.",
        quoted.join("\n")
    )
}

/// Thread title: the question's first line, at most 80 characters (Discord allows 100).
pub fn thread_name(question: &str) -> String {
    let first = question
        .lines()
        .find(|l| !l.trim().is_empty())
        .unwrap_or("질문")
        .trim();
    let mut name: String = first.chars().take(80).collect();
    if first.chars().count() > 80 {
        name.push('…');
    }
    name
}

/// Day number in KST, for the daily question count.
pub fn kst_day(unix: i64) -> i64 {
    (unix + 9 * 3600).div_euclid(86_400)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrong_room_points_to_the_room() {
        assert!(wrong_room_text(&[]).contains("`/도움말`"));
        assert_eq!(
            wrong_room_text(&["1".into()]),
            "<#1>에서 `/질문`을 써 주세요."
        );
        assert!(wrong_room_text(&["1".into(), "2".into()]).ends_with("<#1>, <#2>"));
        // Discord embed limits: title 256, field name 256, field value 1024.
        for g in [&TALK_ROOM_GUIDE, &HELP_GUIDE] {
            assert!(g.title.chars().count() <= 256);
            for (n, v) in g.fields {
                assert!(n.chars().count() <= 256 && v.chars().count() <= 1024);
            }
        }
    }

    #[test]
    fn question_post_shows_asker_and_quoted_question() {
        assert_eq!(
            question_post(7, " 로그인 방식이 뭐야?\n자세히 "),
            "<@7>님의 질문\n> 로그인 방식이 뭐야?\n> 자세히\n\n아래 스레드에서 답할게요."
        );
        // 1000 characters (the option limit) still fit in a 2000-character message.
        assert!(question_post(u64::MAX, &"가".repeat(1000)).chars().count() < 2000);
    }

    #[test]
    fn thread_names_are_short_first_lines() {
        assert_eq!(
            thread_name("로그인 방식이 뭐야?\n자세히"),
            "로그인 방식이 뭐야?"
        );
        assert_eq!(thread_name("\n\n  "), "질문");
        let long = "가".repeat(90);
        assert_eq!(thread_name(&long).chars().count(), 81);
    }

    #[test]
    fn kst_day_rolls_over_at_kst_midnight() {
        // 2026-12-01 00:00 KST = 1796050800
        let midnight = 1_796_050_800;
        assert_eq!(kst_day(midnight - 1) + 1, kst_day(midnight));
        assert_eq!(kst_day(midnight), kst_day(midnight + 86_399));
    }
}
