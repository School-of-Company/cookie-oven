//! To-do approval (#32): candidates from the wiki are posted to the channel set with
//! `/투두 등록` (none: approval is off), with
//! 승인/거절 buttons. Only an approved candidate is sent to Hub `create_task`; nothing else
//! registers. A run that stopped mid-registration is reported, never retried.
//!
//! The Hub project is the one whose key or name equals the candidate's cookie project
//! (case-insensitive, from `list_projects`); `HUB_PROJECTS` (`project:HUBKEY,...`) overrides
//! names that differ.
//!
//! Env: `HUB_PROJECTS` (optional) and the
//! hub-client vars (`HUB_BASE_URL`, `HUB_READ_TOKEN`, `HUB_WRITE_TOKEN`).
//! Logs carry candidate ids and counts, never titles or descriptions.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use common::{TodoCandidate, TodoStatus};
use hub_client::{HubClient, NewTask, Scope};
use serenity::all::{
    ButtonStyle, ChannelId, ComponentInteraction, Context, CreateActionRow, CreateButton,
    CreateEmbed, CreateInteractionResponse, CreateInteractionResponseFollowup,
    CreateInteractionResponseMessage, CreateMessage, EditMessage, MessageId,
};
use tracing::{info, warn};

use crate::commands::{Ctx, Data, Error, audit, now, reply as reply_cmd};
use crate::store::{SOURCE, lock};

const POLL: Duration = Duration::from_secs(60);
const PREFIX: &str = "todo:";
/// Hub's `create_task` title limit.
const HUB_TITLE_MAX: usize = 200;

pub struct Todo {
    hub: Option<HubClient>,
    /// Hub token expiry dates from env (#33).
    pub(crate) tokens: Vec<crate::hub_token::TokenExpiry>,
    /// cookie project → Hub project key, for names that differ. Others match by name.
    projects: HashMap<String, String>,
    started: AtomicBool,
}

impl Todo {
    pub fn from_env() -> Arc<Self> {
        let get = |k: &str| std::env::var(k).ok().filter(|v| !v.trim().is_empty());
        let hub = HubClient::from_env()
            .inspect_err(|e| warn!("hub client unavailable; approvals cannot register: {e}"))
            .ok();
        let projects = parse_projects(&get("HUB_PROJECTS").unwrap_or_default());
        Arc::new(Self {
            hub,
            tokens: crate::hub_token::from_env(),
            projects,
            started: AtomicBool::new(false),
        })
    }

    /// The Hub client and project key for `project`, or why an approval cannot register.
    /// Checked before any state moves.
    /// The Hub client if it can write, or why not.
    pub(crate) fn writer(&self) -> Result<&HubClient, String> {
        match &self.hub {
            None => Err("Hub 연결 설정이 없어 Hub에 쓸 수 없습니다.".into()),
            Some(h) if !h.can_write() => Err("Hub 쓰기 토큰이 없어 Hub에 쓸 수 없습니다.".into()),
            Some(h) => Ok(h),
        }
    }

    async fn target(&self, project: &str) -> Result<(&HubClient, String), String> {
        let hub = self.writer()?;
        if let Some(key) = self.projects.get(project) {
            return Ok((hub, key.clone()));
        }
        let listed = hub
            .call(Scope::Read, "list_projects", serde_json::json!({}))
            .await
            .map_err(|e| {
                warn!(error = %e, "hub list_projects failed");
                crate::hub_token::auth_hint(&e)
                    .unwrap_or("Hub 프로젝트 목록을 읽지 못했습니다. 잠시 뒤 다시 눌러 주세요.")
                    .to_owned()
            })?;
        match_project(&listed.structured, project).map(|k| (hub, k)).ok_or_else(|| {
            format!(
                "Hub에서 `{project}` 프로젝트를 찾지 못했습니다. Hub 프로젝트 키나 이름을 쿠키 프로젝트 이름과 맞추거나 `HUB_PROJECTS`에 적어 주세요."
            )
        })
    }
}

/// The key of the one project in `list_projects` output whose key or name equals `project`,
/// ignoring case and surrounding spaces. A key match wins over a name match.
fn match_project(structured: &serde_json::Value, project: &str) -> Option<String> {
    let want = project.trim().to_lowercase();
    let projects = structured["projects"].as_array()?;
    let by = |field: &str| {
        projects.iter().find_map(|p| {
            let v = p[field].as_str()?.trim().to_lowercase();
            (v == want)
                .then(|| p["key"].as_str().map(str::to_owned))
                .flatten()
        })
    };
    by("key").or_else(|| by("name"))
}

/// `expo:EXPO,cookie:COOKIE`. Malformed entries are dropped.
fn parse_projects(raw: &str) -> HashMap<String, String> {
    raw.split(',')
        .filter_map(|e| e.split_once(':'))
        .map(|(p, k)| (p.trim().to_owned(), k.trim().to_owned()))
        .filter(|(p, k)| !p.is_empty() && !k.is_empty())
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Click {
    Approve(i64),
    Reject(i64),
}

fn parse_click(custom_id: &str) -> Option<Click> {
    let (action, id) = custom_id.strip_prefix(PREFIX)?.split_once(':')?;
    let id = id.parse().ok()?;
    match action {
        "approve" => Some(Click::Approve(id)),
        "reject" => Some(Click::Reject(id)),
        _ => None,
    }
}

/// The Hub task: no assignee, due date and source in the description.
fn new_task(t: &TodoCandidate, project_key: &str, approver: &str) -> NewTask {
    NewTask {
        project_key: project_key.to_owned(),
        title: hub_title(&t.title),
        description: Some(hub_description(
            &t.description,
            t.due.as_deref(),
            &t.source_note,
            &format!("쿠키 봇 등록 · 승인: {approver}"),
        )),
        ..Default::default()
    }
}

pub(crate) fn hub_title(title: &str) -> String {
    title.chars().take(HUB_TITLE_MAX).collect()
}

/// The Hub description: the text, then the due date, the source note and who decided. Hub
/// shows the token owner as the actor, so the approver is written here.
pub(crate) fn hub_description(
    description: &str,
    due: Option<&str>,
    note: &str,
    by: &str,
) -> String {
    let mut d = description.to_owned();
    if let Some(due) = due {
        d.push_str(&format!("\n\n기한: {due}"));
    }
    d.push_str(&format!("\n출처: {note}\n{by}"));
    d.trim().to_owned()
}

/// The clicker's server nickname, else display name, else user name.
pub(crate) fn display_name(c: &ComponentInteraction) -> String {
    c.member
        .as_ref()
        .and_then(|m| m.nick.clone())
        .or_else(|| c.user.global_name.clone())
        .unwrap_or_else(|| c.user.name.clone())
}

pub(crate) fn embed(t: &TodoCandidate, state: &str) -> CreateEmbed {
    let desc: String = t.description.chars().take(3500).collect();
    CreateEmbed::new()
        .title(t.title.chars().take(250).collect::<String>())
        .description(desc)
        .field("프로젝트", &t.project, true)
        .field("기한", t.due.as_deref().unwrap_or("없음"), true)
        .field("출처", &t.source_note, false)
        .field("상태", state, false)
        .footer(serenity::all::CreateEmbedFooter::new(format!(
            "후보 #{}",
            t.id
        )))
}

fn buttons(id: i64) -> Vec<CreateActionRow> {
    vec![CreateActionRow::Buttons(vec![
        CreateButton::new(format!("{PREFIX}approve:{id}"))
            .label("승인")
            .style(ButtonStyle::Success),
        CreateButton::new(format!("{PREFIX}reject:{id}"))
            .label("거절")
            .style(ButtonStyle::Danger),
    ])]
}

/// 투두 후보 승인 채널을 관리해요
#[poise::command(
    slash_command,
    rename = "투두",
    guild_only,
    subcommands("set_channel", "clear_channel"),
    subcommand_required
)]
pub async fn todo_cmd(_: Ctx<'_>) -> Result<(), Error> {
    Ok(())
}

/// 이 채널을 투두 승인 채널로 정해요 (비공개 채널을 권장해요)
#[poise::command(slash_command, rename = "등록", guild_only, ephemeral)]
async fn set_channel(ctx: Ctx<'_>) -> Result<(), Error> {
    let id = ctx.channel_id().to_string();
    let collecting = lock(&ctx.data().db).is_collecting(SOURCE, &id)?;
    if collecting {
        return reply_cmd(ctx, "수집 중인 채널은 투두 승인 채널이 될 수 없어요").await;
    }
    lock(&ctx.data().db).set_todo_channel(Some(&id))?;
    info!(channel_id = id, "todo channel set");
    audit(ctx, "투두 채널 등록", Some(&id));
    reply_cmd(
        ctx,
        format!("<#{id}>을 투두 승인 채널로 정했어요. 새 후보가 1분 안에 여기 올라와요. 채널을 볼 수 있는 사람은 누구나 승인할 수 있어요."),
    )
    .await
}

/// 투두 승인 채널 지정을 풀어요 (승인이 꺼져요)
#[poise::command(slash_command, rename = "해제", guild_only, ephemeral)]
async fn clear_channel(ctx: Ctx<'_>) -> Result<(), Error> {
    lock(&ctx.data().db).set_todo_channel(None)?;
    info!("todo channel cleared");
    audit(ctx, "투두 채널 해제", None);
    reply_cmd(
        ctx,
        "투두 승인 채널을 해제했어요. 새 후보는 다시 등록할 때까지 올라오지 않아요.",
    )
    .await
}

/// Runs `f` on the database. Any lock or query error is None; the guard never outlives this.
pub(crate) fn with_db<T>(
    data: &Data,
    f: impl FnOnce(&mut common::Db) -> anyhow::Result<T>,
) -> Option<T> {
    data.db.lock().ok().and_then(|mut db| f(&mut db).ok())
}

/// The approval channel from `/투두 등록`, if set.
pub(crate) fn channel(data: &Data) -> Option<ChannelId> {
    with_db(data, |db| db.todo_channel())
        .flatten()
        .and_then(|c| c.parse().ok())
        .map(ChannelId::new)
}

/// Starts the poster once per process (ready fires again after reconnects).
pub fn start(data: &Data, ctx: &Context) {
    let todo = data.todo.clone();
    if todo.started.swap(true, Ordering::SeqCst) {
        return;
    }
    let (data, ctx) = (data.clone(), ctx.clone());
    tokio::spawn(async move {
        let mut reported = false;
        let mut alerted_day = None;
        loop {
            if let Some(ch) = channel(&data) {
                // Token expiry, once per KST day.
                let day = (now() + 9 * 3600).div_euclid(86_400);
                if alerted_day != Some(day) {
                    alerted_day = Some(day);
                    for text in crate::hub_token::alerts(&todo.tokens, now()) {
                        if let Err(e) = ch.say(&ctx.http, text).await {
                            warn!(error = %e, "token expiry notice failed");
                        }
                    }
                }
                if !reported {
                    report_stuck(&data, ch, &ctx).await;
                    reported = true;
                }
                post_new(&data, ch, &ctx).await;
                refresh_stale(&data, &ctx).await;
                crate::todo_change::sync(&data, ch, &ctx).await;
            }
            tokio::time::sleep(POLL).await;
        }
    });
}

/// Rows left approved or registering by an earlier run. The Hub call may have landed, so a
/// person checks Hub; nothing retries.
async fn report_stuck(data: &Data, channel: ChannelId, ctx: &Context) {
    let found = with_db(data, |db| {
        Ok((db.stuck_todo_candidates()?, db.stuck_todo_changes()?))
    });
    let Some((stuck, changes)) = found else {
        return warn!("stuck to-do lookup failed");
    };
    if stuck.is_empty() && changes.is_empty() {
        return;
    }
    let ids: Vec<String> = stuck
        .iter()
        .map(|t| format!("#{}", t.id))
        .chain(changes.iter().map(|c| format!("#{}(수정)", c.candidate_id)))
        .collect();
    warn!(
        count = ids.len(),
        "to-do candidates stopped mid-registration"
    );
    let text = format!(
        "⚠️ 등록 도중 멈춘 투두 후보가 있습니다: {}\nHub에 이미 생겼는지 확인해 주세요. 자동으로 다시 등록하지 않습니다.",
        ids.join(", ")
    );
    if let Err(e) = channel.say(&ctx.http, text).await {
        warn!(error = %e, "stuck to-do notice failed");
    }
}

async fn post_new(data: &Data, channel: ChannelId, ctx: &Context) {
    let new = match with_db(data, |db| db.unposted_todo_candidates()) {
        Some(n) => n,
        _ => return warn!("to-do candidate lookup failed"),
    };
    for t in new {
        let msg = CreateMessage::new()
            .embed(embed(&t, "승인 대기"))
            .components(buttons(t.id));
        match channel.send_message(&ctx.http, msg).await {
            Ok(m) => {
                let saved = with_db(data, |db| {
                    db.set_todo_posted(t.id, &channel.to_string(), &m.id.to_string())
                });
                if !matches!(saved, Some(())) {
                    warn!(id = t.id, "to-do posted but not marked; it may post again");
                }
            }
            Err(e) => return warn!(id = t.id, error = %e, "to-do post failed; next poll retries"),
        }
    }
}

/// Edits cards that show old content: changed candidates get the new content and keep their
/// buttons, cancelled ones lose them.
async fn refresh_stale(data: &Data, ctx: &Context) {
    for t in with_db(data, |db| db.stale_todo_candidates()).unwrap_or_default() {
        if let (Some(ch), Some(m)) = (&t.channel_id, &t.message_id) {
            let (state, rows) = match t.status {
                TodoStatus::Candidate => (
                    "내용이 바뀌었어요 · 다시 확인 후 승인해 주세요",
                    buttons(t.id),
                ),
                TodoStatus::Cancelled => ("요구사항 변경으로 취소됨", vec![]),
                _ => ("상태 변경됨", vec![]),
            };
            let edit = EditMessage::new().embed(embed(&t, state)).components(rows);
            let target = (ch.parse::<u64>().ok(), m.parse::<u64>().ok());
            let (Some(ch), Some(m)) = target else {
                continue;
            };
            if let Err(e) = ChannelId::new(ch)
                .edit_message(&ctx.http, MessageId::new(m), edit)
                .await
            {
                // Deleted card or lost access: nothing to fix by retrying.
                warn!(id = t.id, error = %e, "to-do card edit failed");
            }
        }
        if with_db(data, |db| db.clear_todo_stale(t.id)).is_none() {
            warn!(id = t.id, "to-do stale flag not cleared");
        }
    }
}

async fn reply(ctx: &Context, c: &ComponentInteraction, text: &str) {
    let r = CreateInteractionResponseMessage::new()
        .content(text)
        .ephemeral(true);
    if let Err(e) = c
        .create_response(&ctx.http, CreateInteractionResponse::Message(r))
        .await
    {
        warn!(error = %e, "to-do reply failed");
    }
}

/// Handles one button click. Returns false when the click is not a to-do button.
pub async fn on_click(data: &Data, ctx: &Context, c: &ComponentInteraction) -> bool {
    let Some(click) = parse_click(&c.data.custom_id) else {
        return false;
    };
    let todo = data.todo.clone();
    if channel(data) != Some(c.channel_id) {
        reply(ctx, c, "지금 투두 승인 채널에서만 누를 수 있습니다.").await;
        return true;
    }
    // Answer within Discord's 3 seconds; the Hub calls come after.
    if let Err(e) = c
        .create_response(&ctx.http, CreateInteractionResponse::Acknowledge)
        .await
    {
        warn!(error = %e, "to-do acknowledge failed");
        return true;
    }
    let id = match click {
        Click::Approve(id) | Click::Reject(id) => id,
    };
    let by = c.user.id.to_string();
    let Some(Some(t)) = with_db(data, |db| db.todo_candidate(id)) else {
        followup(ctx, c, "후보를 찾을 수 없습니다.").await;
        return true;
    };
    let target = match click {
        Click::Approve(_) => match todo.target(&t.project).await {
            Ok(target) => Some(target),
            Err(why) => {
                followup(ctx, c, &why).await;
                return true;
            }
        },
        Click::Reject(_) => None,
    };
    let to = if target.is_some() {
        TodoStatus::Approved
    } else {
        TodoStatus::Rejected
    };
    let moved = with_db(data, |db| {
        db.move_todo(id, TodoStatus::Candidate, to, Some(&by), None, now())
    });
    if !matches!(moved, Some(true)) {
        followup(ctx, c, "이미 처리된 후보입니다.").await;
        return true;
    }
    info!(id, approved = target.is_some(), "to-do decided");
    let who = format!("<@{by}>");
    // One edit per click, after the outcome is known: an earlier "등록 중" edit sometimes
    // stayed as the final card (seen 2026-12-07, twice; cause not found).
    let Some((hub, key)) = target else {
        edit(ctx, c, &t, &format!("거절 ({who})")).await;
        return true;
    };
    let state = register(data, hub, &key, &t, &display_name(c)).await;
    edit(ctx, c, &t, &format!("{state} ({who})")).await;
    true
}

/// Replaces the candidate message's embed and removes its buttons.
async fn edit(ctx: &Context, c: &ComponentInteraction, t: &TodoCandidate, state: &str) {
    let e = EditMessage::new().embed(embed(t, state)).components(vec![]);
    if let Err(e) = edit_clicked(ctx, c, e).await {
        warn!(id = t.id, error = %e, "to-do message edit failed");
    }
}

/// Edits the card that was clicked, by channel and message id with the bot token.
// The serenity error is returned as-is for the caller to log; boxing it would change no behavior.
#[allow(clippy::result_large_err)]
pub(crate) async fn edit_clicked(
    ctx: &Context,
    c: &ComponentInteraction,
    e: EditMessage,
) -> serenity::Result<()> {
    let r = c
        .channel_id
        .edit_message(&ctx.http, c.message.id, e)
        .await
        .map(drop);
    tracing::debug!(message_id = %c.message.id, ok = r.is_ok(), "clicked card edited");
    r
}

/// A private note to the clicker after the click was acknowledged.
pub(crate) async fn followup(ctx: &Context, c: &ComponentInteraction, text: &str) {
    let f = CreateInteractionResponseFollowup::new()
        .content(text)
        .ephemeral(true);
    if let Err(e) = c.create_followup(&ctx.http, f).await {
        warn!(error = %e, "to-do follow-up failed");
    }
}

/// approved → registering → registered | failed. Returns the state line to show.
async fn register(
    data: &Data,
    hub: &HubClient,
    key: &str,
    t: &TodoCandidate,
    approver: &str,
) -> String {
    let started = with_db(data, |db| {
        db.move_todo(
            t.id,
            TodoStatus::Approved,
            TodoStatus::Registering,
            None,
            None,
            now(),
        )
    });
    if !matches!(started, Some(true)) {
        return "승인됨, 등록 시작 실패: 운영자 확인 필요".into();
    }
    match hub.create_task(&new_task(t, key, approver)).await {
        Ok(out) => {
            // Hub shows the id when a task has no key (`label` in the server's MCP code).
            let task = &out.structured["task"];
            let hub_key = task["key"]
                .as_str()
                .or(task["id"].as_str())
                .map(str::to_owned);
            let done = with_db(data, |db| {
                db.move_todo(
                    t.id,
                    TodoStatus::Registering,
                    TodoStatus::Registered,
                    None,
                    hub_key.as_deref(),
                    now(),
                )
            });
            if !matches!(done, Some(true)) {
                warn!(id = t.id, "registered in Hub but state not saved");
            }
            info!(id = t.id, "to-do registered in Hub");
            format!("Hub 등록 완료 {}", hub_key.as_deref().unwrap_or(""))
        }
        Err(e) => {
            // The call may still have landed (timeout): failed, and a person checks.
            warn!(id = t.id, error = %e, "hub create_task failed");
            let _ = with_db(data, |db| {
                db.move_todo(
                    t.id,
                    TodoStatus::Registering,
                    TodoStatus::Failed,
                    None,
                    None,
                    now(),
                )
            });
            match crate::hub_token::auth_hint(&e) {
                // Refused at the door: nothing was created.
                Some(hint) => format!("Hub 등록 안 됨: {hint}"),
                None => "Hub 등록 실패: Hub에 생겼는지 확인 후 직접 등록해 주세요".into(),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn clicks() {
        assert_eq!(parse_click("todo:approve:7"), Some(Click::Approve(7)));
        assert_eq!(parse_click("todo:reject:12"), Some(Click::Reject(12)));
        assert_eq!(parse_click("todo:approve:x"), None);
        assert_eq!(parse_click("other:approve:1"), None);
        assert_eq!(parse_click("todo:delete:1"), None);
    }

    #[test]
    fn hub_projects_match_by_key_then_name() {
        let listed = serde_json::json!({ "projects": [
            { "key": "EXPO", "name": "광산 엑스포" },
            { "key": "WEB", "name": "expo" },
            { "key": "CK", "name": " Cookie " },
        ]});
        assert_eq!(match_project(&listed, "expo").as_deref(), Some("EXPO"));
        assert_eq!(match_project(&listed, "cookie").as_deref(), Some("CK"));
        assert_eq!(
            match_project(&listed, "광산 엑스포").as_deref(),
            Some("EXPO")
        );
        assert_eq!(match_project(&listed, "none"), None);
        assert_eq!(match_project(&serde_json::json!({}), "expo"), None);
    }

    #[test]
    fn projects() {
        let m = parse_projects("expo:EXPO, cookie : CK,bad,:X,y:");
        assert_eq!(m.len(), 2);
        assert_eq!(m["cookie"], "CK");
    }

    #[test]
    fn task_has_due_in_description_and_no_assignee() {
        let t = TodoCandidate {
            id: 1,
            project: "expo".into(),
            title: "가".repeat(300),
            description: "로그인 화면 수정".into(),
            due: Some("2026-12-20".into()),
            source_note: "notes/decision/a.md".into(),
            status: TodoStatus::Approved,
            hub_task_key: None,
            decided_by: None,
            channel_id: None,
            message_id: None,
        };
        let n = new_task(&t, "EXPO", "홍길동");
        assert_eq!(n.project_key, "EXPO");
        assert_eq!(n.title.chars().count(), HUB_TITLE_MAX);
        let d = n.description.unwrap();
        assert!(d.contains("기한: 2026-12-20") && d.contains("notes/decision/a.md"));
        assert!(d.ends_with("쿠키 봇 등록 · 승인: 홍길동"));
        assert!(n.assignee_ids.is_empty());
    }
}
