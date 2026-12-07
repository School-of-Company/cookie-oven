//! Change cards for registered to-dos (#32 follow-up). When the generator judges that a
//! registered to-do changed (#36), a card shows before → after with [Hub 작업 수정] [무시].
//! Only the button calls Hub `update_task` (title and description; assignee and status stay).
//! A cancel judgment posts a notice only: work may be under way, so people close it in Hub.

use common::{ChangeOp, ChangeStatus, TodoCandidate, TodoChange};
use hub_client::Scope;
use serenity::all::{
    ButtonStyle, ChannelId, ComponentInteraction, Context, CreateActionRow, CreateButton,
    CreateEmbed, CreateEmbedFooter, CreateInteractionResponse, CreateMessage,
    EditInteractionResponse, EditMessage, MessageId,
};
use tracing::{info, warn};

use crate::commands::{Data, now};
use crate::todo::{channel, display_name, followup, hub_description, hub_title, with_db};

const PREFIX: &str = "todochg:";

#[derive(Debug, PartialEq, Eq)]
enum Click {
    Apply(i64),
    Ignore(i64),
}

fn parse_click(custom_id: &str) -> Option<Click> {
    let (action, id) = custom_id.strip_prefix(PREFIX)?.split_once(':')?;
    let id = id.parse().ok()?;
    match action {
        "apply" => Some(Click::Apply(id)),
        "ignore" => Some(Click::Ignore(id)),
        _ => None,
    }
}

/// `before → after`, or the value alone when it did not change.
fn diff(before: &str, after: &str) -> String {
    let cut = |s: &str| s.chars().take(400).collect::<String>();
    if before == after {
        cut(after)
    } else {
        format!("~~{}~~\n→ {}", cut(before), cut(after))
    }
}

fn card(t: &TodoCandidate, c: &TodoChange, state: &str) -> CreateEmbed {
    let key = t.hub_task_key.as_deref().unwrap_or("?");
    let e = match c.op {
        ChangeOp::Update => CreateEmbed::new()
            .title(format!("변경 제안 · {key}"))
            .field("제목", diff(&t.title, &c.title), false)
            .field(
                "기한",
                diff(
                    t.due.as_deref().unwrap_or("없음"),
                    c.due.as_deref().unwrap_or("없음"),
                ),
                true,
            )
            .field("설명", diff(&t.description, &c.description), false),
        ChangeOp::Cancel => CreateEmbed::new()
            .title(format!("취소 제안 · {key}"))
            .field("작업", t.title.chars().take(250).collect::<String>(), false)
            .field(
                "처리",
                "이미 진행 중일 수 있어 자동으로 닫지 않아요. Hub에서 직접 정리해 주세요.",
                false,
            ),
    };
    e.field(
        "이유 (LLM 판단)",
        c.reason.chars().take(500).collect::<String>(),
        false,
    )
    .field("출처", &t.source_note, false)
    .field("상태", state, false)
    .footer(CreateEmbedFooter::new(format!(
        "후보 #{} · 제안 #{}",
        t.id, c.id
    )))
}

fn buttons(id: i64) -> Vec<CreateActionRow> {
    vec![CreateActionRow::Buttons(vec![
        CreateButton::new(format!("{PREFIX}apply:{id}"))
            .label("Hub 작업 수정")
            .style(ButtonStyle::Primary),
        CreateButton::new(format!("{PREFIX}ignore:{id}"))
            .label("무시")
            .style(ButtonStyle::Secondary),
    ])]
}

/// Posts new proposals and edits cards of superseded ones. Called by the to-do poster.
pub async fn sync(data: &Data, ch: ChannelId, ctx: &Context) {
    let Some((new, stale)) = with_db(data, |db| {
        Ok((db.unposted_todo_changes()?, db.stale_todo_changes()?))
    }) else {
        return warn!("to-do change lookup failed");
    };
    for c in new {
        let Some(Some(t)) = with_db(data, |db| db.todo_candidate(c.candidate_id)) else {
            continue;
        };
        let (state, rows) = match c.op {
            ChangeOp::Update => ("확인 대기", buttons(c.id)),
            ChangeOp::Cancel => ("알림", vec![]),
        };
        let msg = CreateMessage::new()
            .embed(card(&t, &c, state))
            .components(rows);
        match ch.send_message(&ctx.http, msg).await {
            Ok(m) => {
                let saved = with_db(data, |db| {
                    db.set_todo_change_posted(c.id, &ch.to_string(), &m.id.to_string())?;
                    if c.op == ChangeOp::Cancel {
                        db.move_todo_change(
                            c.id,
                            ChangeStatus::Pending,
                            ChangeStatus::Notified,
                            None,
                            now(),
                        )?;
                    }
                    Ok(())
                });
                if saved.is_none() {
                    warn!(
                        id = c.id,
                        "change card posted but not marked; it may post again"
                    );
                }
            }
            Err(e) => {
                return warn!(id = c.id, error = %e, "change card post failed; next poll retries");
            }
        }
    }
    for c in stale {
        let Some(Some(t)) = with_db(data, |db| db.todo_candidate(c.candidate_id)) else {
            continue;
        };
        let ids = (
            c.channel_id.as_deref().and_then(|v| v.parse().ok()),
            c.message_id.as_deref().and_then(|v| v.parse().ok()),
        );
        if let (Some(chan), Some(m)) = ids {
            let edit = EditMessage::new()
                .embed(card(&t, &c, "새 변경 제안으로 대체됨"))
                .components(vec![]);
            if let Err(e) = ChannelId::new(chan)
                .edit_message(&ctx.http, MessageId::new(m), edit)
                .await
            {
                warn!(id = c.id, error = %e, "change card edit failed");
            }
        }
        if with_db(data, |db| db.clear_todo_change_stale(c.id)).is_none() {
            warn!(id = c.id, "change stale flag not cleared");
        }
    }
}

async fn edit(
    ctx: &Context,
    c: &ComponentInteraction,
    t: &TodoCandidate,
    ch: &TodoChange,
    state: &str,
) {
    let e = EditInteractionResponse::new()
        .embed(card(t, ch, state))
        .components(vec![]);
    if let Err(e) = c.edit_response(&ctx.http, e).await {
        warn!(id = ch.id, error = %e, "change card edit failed");
    }
}

/// Handles one change-card button. Returns false when the click is not one.
pub async fn on_click(data: &Data, ctx: &Context, c: &ComponentInteraction) -> bool {
    let Some(click) = parse_click(&c.data.custom_id) else {
        return false;
    };
    if let Err(e) = c
        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
        .await
    {
        warn!(error = %e, "change acknowledge failed");
        return true;
    }
    if channel(data) != Some(c.channel_id) {
        followup(ctx, c, "지금 투두 승인 채널에서만 누를 수 있습니다.").await;
        return true;
    }
    let id = match click {
        Click::Apply(id) | Click::Ignore(id) => id,
    };
    let found = with_db(data, |db| {
        let ch = db.todo_change(id)?;
        let t = match &ch {
            Some(ch) => db.todo_candidate(ch.candidate_id)?,
            None => None,
        };
        Ok(ch.zip(t))
    });
    let Some(Some((change, t))) = found else {
        followup(ctx, c, "제안을 찾을 수 없습니다.").await;
        return true;
    };
    let by = c.user.id.to_string();
    let who = format!("<@{by}>");
    let hub = match click {
        Click::Ignore(_) => None,
        Click::Apply(_) => match data.todo.writer() {
            Ok(h) if t.hub_task_key.is_some() => Some(h),
            Ok(_) => {
                followup(
                    ctx,
                    c,
                    "Hub 작업 키가 없어 수정할 수 없습니다. Hub에서 직접 고쳐 주세요.",
                )
                .await;
                return true;
            }
            Err(why) => {
                followup(ctx, c, &why).await;
                return true;
            }
        },
    };
    let to = if hub.is_some() {
        ChangeStatus::Applying
    } else {
        ChangeStatus::Ignored
    };
    let moved = with_db(data, |db| {
        db.move_todo_change(id, ChangeStatus::Pending, to, Some(&by), now())
    });
    if moved != Some(true) {
        followup(ctx, c, "이미 처리된 제안입니다.").await;
        return true;
    }
    info!(id, apply = hub.is_some(), "to-do change decided");
    let Some(hub) = hub else {
        edit(ctx, c, &t, &change, &format!("무시함 ({who})")).await;
        return true;
    };
    edit(ctx, c, &t, &change, &format!("수정 중 ({who})")).await;
    let args = serde_json::json!({
        "key": t.hub_task_key,
        "title": hub_title(&change.title),
        "description": hub_description(
            &change.description,
            change.due.as_deref(),
            &t.source_note,
            &format!("쿠키 봇 수정 · 승인: {}", display_name(c)),
        ),
    });
    let (to, state) = match hub.call(Scope::Write, "update_task", args).await {
        Ok(_) => (ChangeStatus::Applied, "Hub 작업 수정 완료"),
        Err(e) => {
            // The call may still have landed (timeout): failed, and a person checks.
            warn!(id, error = %e, "hub update_task failed");
            if let Some(hint) = crate::hub_token::auth_hint(&e) {
                followup(ctx, c, hint).await;
            }
            (
                ChangeStatus::Failed,
                "수정 실패: Hub에서 직접 확인하고 고쳐 주세요",
            )
        }
    };
    let saved = with_db(data, |db| {
        db.move_todo_change(id, ChangeStatus::Applying, to, None, now())
    });
    if saved != Some(true) {
        warn!(id, "change result not saved");
    }
    edit(ctx, c, &t, &change, &format!("{state} ({who})")).await;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks() {
        assert_eq!(parse_click("todochg:apply:3"), Some(Click::Apply(3)));
        assert_eq!(parse_click("todochg:ignore:4"), Some(Click::Ignore(4)));
        assert_eq!(parse_click("todo:approve:1"), None);
        assert_eq!(parse_click("todochg:apply:x"), None);
    }

    #[test]
    fn diffs() {
        assert_eq!(diff("a", "a"), "a");
        assert_eq!(diff("12/14", "12/21"), "~~12/14~~\n→ 12/21");
    }
}
