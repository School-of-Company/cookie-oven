//! Asks the model for notes for one message group, checks each proposal, and retries when a
//! check fails.
//!
//! The model only proposes. Nothing is written here. A group that still fails after
//! `max_attempts` ends with [`GenerateError::ValidationFailed`]. It is never skipped silently,
//! so the caller must not move `last_seq` past it.
//! Feedback sent back to the model names check numbers and messages only, never note text.

use std::collections::{BTreeSet, HashSet};
use std::path::Path;

use llm_client::{ChatOutcome, ChatRequest, DEFAULT_CHAT_MODEL, FinishReason, Message, ToolCall};
use llm_verify::{MessageIndex, SourceId};

use crate::group::Group;
use crate::index::{SourceSet, StemMap, WikiIndex};
use crate::model::{ModelError, NoteModel};
use crate::note::normalize_newlines;
use crate::prompt::{
    DEFAULT_INDEX_LIMIT, DEFAULT_RELATED_LIMIT, RelatedNote, build_system_prompt, render_group,
    render_index, render_related, select_related,
};
use crate::tools::{Proposal, SkipReason, parse_proposal, tool_definitions};
use crate::validate::{
    ExistingNotes, FactMap, ValidationContext, Violation, existing_note_of, facts_of, validate_note,
};

/// Check number for rules that are about the response, not the note checklist in `CLAUDE.md`.
pub const CHECK_RESPONSE: u8 = 0;

/// Default longest note, in characters, whose full text is shown to the model.
pub const DEFAULT_MAX_NOTE_CHARS: usize = 6000;

/// Limits for one generation call.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GenerateConfig {
    /// Model name sent with each request.
    pub model: String,
    /// `max_tokens` for each request. Required by the budget layer.
    pub max_tokens: u64,
    /// Attempts for one group, the first try included. Values below 1 act as 1.
    pub max_attempts: u32,
    /// Most `write_note` calls allowed in one response.
    pub max_notes_per_group: usize,
    /// Most existing notes listed in the prompt.
    pub index_limit: usize,
    /// Longest existing note, in characters, whose full text is shown to the model. A longer note
    /// is listed as not updatable.
    pub max_note_chars: usize,
}

impl Default for GenerateConfig {
    fn default() -> Self {
        Self {
            model: DEFAULT_CHAT_MODEL.to_owned(),
            max_tokens: 4096,
            max_attempts: 3,
            max_notes_per_group: 5,
            index_limit: DEFAULT_INDEX_LIMIT,
            max_note_chars: DEFAULT_MAX_NOTE_CHARS,
        }
    }
}

/// What one group is checked against: the notes already in the wiki and the wiki folder they are
/// read from.
pub struct GroupScope<'a> {
    /// The notes already in the wiki.
    pub index: &'a WikiIndex,
    /// The wiki folder. Related notes are read from here.
    pub wiki_root: &'a Path,
    /// Source ids deleted in this batch. A rewrite may drop these.
    pub deleted: &'a HashSet<SourceId>,
}

/// Facts the caller adds to the index scan. Used for notes written earlier in the same run.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct RunContext {
    /// Source ids cited by notes written earlier in this run.
    pub extra_sources: SourceSet,
    /// File stems written earlier in this run, with their paths.
    pub extra_stems: StemMap,
    /// Facts of the notes written earlier in this run, by file stem.
    pub extra_facts: FactMap,
}

/// One note the model proposed and that passed every check.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProposedNote {
    /// Path relative to the wiki folder.
    pub path: String,
    /// Full markdown, frontmatter included.
    pub content: String,
}

/// The result for one group.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GroupOutcome {
    /// Notes that passed every check. Never empty.
    Notes(Vec<ProposedNote>),
    /// The model judged that no note is written for this group. `reason` is one fixed value.
    Skipped { reason: SkipReason },
}

/// Why generation for one group failed.
#[derive(Debug, thiserror::Error)]
pub enum GenerateError {
    /// The model call failed. Check [`ModelError::is_run_fatal`]: `true` means stop the run.
    /// `false` means the group can be tried again in a later run.
    #[error("model call failed")]
    Model(#[from] ModelError),
    /// Every attempt failed a check. `violations` are from the last attempt.
    #[error("proposals failed validation after {attempts} attempts")]
    ValidationFailed {
        attempts: u32,
        violations: Vec<Violation>,
    },
}

/// Generates notes for `group`, or a skip, or a failure.
///
/// `claude_md` is the wiki's `CLAUDE.md` text. `scope` holds the existing notes. `ctx` adds what
/// earlier groups in this run wrote.
pub async fn generate_group<M: NoteModel>(
    model: &M,
    claude_md: &str,
    group: &Group,
    scope: &GroupScope<'_>,
    ctx: &RunContext,
    config: &GenerateConfig,
) -> Result<GroupOutcome, GenerateError> {
    let max_attempts = config.max_attempts.max(1);
    let index = scope.index;
    let wiki_sources = index.known_source_ids();
    let group_ids: Vec<SourceId> = group
        .records
        .iter()
        .filter_map(|r| SourceId::parse(&r.source_id))
        .collect();
    let group_sources: SourceSet = group_ids.iter().cloned().collect();
    let allowed = AllowedSources(vec![&group_sources, &wiki_sources, &ctx.extra_sources]);
    let mut existing_stems = index.file_stems();
    existing_stems.extend(ctx.extra_stems.clone());
    let mut existing_facts = index.note_facts();
    existing_facts.extend(ctx.extra_facts.clone());

    let related = related_notes(scope, &group_ids);
    let mut user_text = format!(
        "## 기존 노트 목록\n{}\n\n",
        render_index(index, config.index_limit)
    );
    if let Some(shown) = render_related(&related, config.max_note_chars) {
        user_text.push_str(&format!("## 관련 기존 노트\n{shown}\n\n"));
    }
    user_text.push_str(&format!(
        "## 정리할 메시지\n{}\n\n위 메시지를 정리해 노트를 제안하라.",
        render_group(group),
    ));
    let mut messages = vec![
        Message::system(build_system_prompt(claude_md)),
        Message::user(user_text),
    ];
    let existing = ExistingView {
        stems: existing_stems,
        facts: existing_facts,
        wiki_paths: index.notes.iter().map(|n| n.path.clone()).collect(),
        updatable: updatable_notes(&related, config.max_note_chars),
        deleted: scope.deleted.clone(),
        earlier_paths: ctx.extra_stems.values().cloned().collect(),
    };

    let mut last_violations = Vec::new();
    for attempt in 1..=max_attempts {
        let mut req = ChatRequest::new(messages.clone());
        req.model = config.model.clone();
        req.max_tokens = Some(config.max_tokens);
        req.tools = tool_definitions();

        let outcome: ChatOutcome = model.propose(&req).await?;
        // A cut-off answer has broken tool-call JSON. The same input is cut at the same place
        // again, so a retry only spends credits. Stop at once.
        if was_truncated(&outcome) {
            return Err(GenerateError::ValidationFailed {
                attempts: attempt,
                violations: vec![response_violation(
                    "응답이 max_tokens 에서 잘림 (LLM_WIKI_MAX_TOKENS 를 올린다)",
                )],
            });
        }
        let calls = first_tool_calls(&outcome);
        match judge(&calls, config.max_notes_per_group, &allowed, &existing) {
            Judgement::Accepted(result) => return Ok(result),
            Judgement::Rejected { violations, retry } => {
                last_violations = violations;
                if attempt < max_attempts {
                    messages.extend(retry);
                }
            }
        }
    }
    Err(GenerateError::ValidationFailed {
        attempts: max_attempts,
        violations: last_violations,
    })
}

/// The existing notes that share a source with the group, with their text read from the wiki
/// folder. A note that cannot be read has `text: None`.
fn related_notes(scope: &GroupScope<'_>, group_ids: &[SourceId]) -> Vec<RelatedNote> {
    select_related(scope.index, group_ids, DEFAULT_RELATED_LIMIT)
        .into_iter()
        .map(|note| RelatedNote {
            path: note.path.clone(),
            text: read_note_text(scope.wiki_root, &note.path),
        })
        .collect()
}

/// The text of one note in the wiki folder, with `\n` line ends. `None` when it cannot be read.
fn read_note_text(wiki_root: &Path, rel_path: &str) -> Option<String> {
    let text = std::fs::read_to_string(wiki_root.join(rel_path)).ok()?;
    Some(normalize_newlines(&text).into_owned())
}

/// The check 13 facts of each related note whose full text was shown. Keyed by path.
fn updatable_notes(related: &[RelatedNote], max_chars: usize) -> ExistingNotes {
    related
        .iter()
        .filter_map(|note| {
            let text = note.full_text(max_chars)?;
            existing_note_of(text).map(|found| (note.path.clone(), found))
        })
        .collect()
}

/// What the wiki already holds, as the checks read it. Built once for each group.
struct ExistingView {
    /// File stems in the wiki and written earlier in this run, with their paths.
    stems: StemMap,
    /// Facts of those notes, by file stem.
    facts: FactMap,
    /// Paths of the notes in the wiki index. Check 13 treats a proposal here as a rewrite.
    wiki_paths: BTreeSet<String>,
    /// Notes whose full text was shown, by path. Only these may be rewritten.
    updatable: ExistingNotes,
    /// Source ids deleted in this batch.
    deleted: HashSet<SourceId>,
    /// Paths of the notes that earlier groups of this run proposed. Check 1 refuses them again.
    earlier_paths: BTreeSet<String>,
}

/// The tool calls of the first choice. Empty when there is no choice.
/// `true` when the first choice stopped because it reached `max_tokens` (or the context limit).
fn was_truncated(outcome: &ChatOutcome) -> bool {
    outcome
        .response
        .first()
        .is_some_and(|choice| choice.finish_reason == Some(FinishReason::Length))
}

fn first_tool_calls(outcome: &ChatOutcome) -> Vec<ToolCall> {
    outcome
        .response
        .first()
        .and_then(|choice| choice.message.tool_calls.clone())
        .unwrap_or_default()
}

/// Ids a note may cite: the group's, the wiki's, and those added earlier in this run.
struct AllowedSources<'a>(Vec<&'a SourceSet>);

impl MessageIndex for AllowedSources<'_> {
    fn contains(&self, id: &SourceId) -> anyhow::Result<bool> {
        for set in &self.0 {
            if set.contains(id)? {
                return Ok(true);
            }
        }
        Ok(false)
    }
}

enum Judgement {
    Accepted(GroupOutcome),
    Rejected {
        violations: Vec<Violation>,
        /// Messages to add before the next attempt: the assistant's calls and their results.
        retry: Vec<Message>,
    },
}

/// Checks one response's tool calls. Pure, so the rules can be tested without a model.
fn judge(
    calls: &[ToolCall],
    max_notes: usize,
    allowed: &AllowedSources<'_>,
    existing: &ExistingView,
) -> Judgement {
    let mut global = Vec::new();
    if calls.is_empty() {
        global.push(response_violation("도구 호출 없음"));
    }
    let mut proposals: Vec<Result<Proposal, _>> = calls.iter().map(parse_proposal).collect();
    let write_count = proposals
        .iter()
        .filter(|p| matches!(p, Ok(Proposal::WriteNote { .. })))
        .count();
    if write_count > max_notes {
        global.push(response_violation(format!(
            "write_note 가 {max_notes}개를 넘음"
        )));
    }
    let skip_count = proposals
        .iter()
        .filter(|p| matches!(p, Ok(Proposal::Skip { .. })))
        .count();
    if skip_count > 0 && calls.len() > 1 {
        global.push(response_violation(
            "skip_group 은 다른 도구 호출과 함께 쓸 수 없음",
        ));
    }

    // Batch stems: file names written in this same response.
    let mut batch_stems = StemMap::new();
    for proposal in proposals.iter().flatten() {
        if let Proposal::WriteNote { path, .. } = proposal {
            batch_stems.insert(stem_of(path), path.clone());
        }
    }
    // A body link to a note that does not exist is plain text, not a reason to reject the group
    // and pay for a retry (#26: one such link stopped a nightly run three times).
    for proposal in proposals.iter_mut().flatten() {
        if let Proposal::WriteNote { content, .. } = proposal {
            *content = unlink_unknown(content, |t| {
                existing.stems.contains_key(t) || batch_stems.contains_key(t)
            });
        }
    }
    // Facts of the notes proposed in this response. A note whose frontmatter cannot be read has
    // no facts here; validate_note reports that note.
    let mut batch_facts = FactMap::new();
    for proposal in proposals.iter().flatten() {
        if let Proposal::WriteNote { path, content, .. } = proposal
            && let Some(facts) = facts_of(content)
        {
            batch_facts.insert(stem_of(path), facts);
        }
    }
    let ctx = ValidationContext {
        allowed_sources: allowed,
        existing_stems: &existing.stems,
        batch_stems: &batch_stems,
        existing_facts: &existing.facts,
        batch_facts: &batch_facts,
        updatable_notes: &existing.updatable,
        wiki_paths: &existing.wiki_paths,
        deleted_sources: &existing.deleted,
        earlier_paths: &existing.earlier_paths,
    };

    let mut all = global.clone();
    let mut retry_per_call = Vec::new();
    let mut notes = Vec::new();
    for (call, proposal) in calls.iter().zip(&proposals) {
        let mut own: Vec<Violation> = Vec::new();
        match proposal {
            Err(err) => own.push(response_violation(format!("도구 형식 오류: {err}"))),
            Ok(Proposal::Skip { .. }) => {}
            Ok(Proposal::WriteNote { path, content, .. }) => {
                own.extend(validate_note(path, content, &ctx));
                if own.is_empty() {
                    notes.push(ProposedNote {
                        path: path.clone(),
                        content: content.clone(),
                    });
                }
            }
        }
        let text = result_text(&global, &own);
        all.extend(own);
        retry_per_call.push((call.id.clone(), text));
    }

    if all.is_empty() {
        let result = match proposals.into_iter().flatten().find_map(|p| match p {
            Proposal::Skip { reason } => Some(reason),
            Proposal::WriteNote { .. } => None,
        }) {
            Some(reason) => GroupOutcome::Skipped { reason },
            None => GroupOutcome::Notes(notes),
        };
        return Judgement::Accepted(result);
    }

    let mut retry = Vec::new();
    if calls.is_empty() {
        retry.push(Message::user(result_text(&global, &[])));
    } else {
        retry.push(Message::assistant_tool_calls(calls.to_vec()));
        for (id, text) in retry_per_call {
            retry.push(Message::tool_result(id, text));
        }
    }
    Judgement::Rejected {
        violations: all,
        retry,
    }
}

/// Replaces `[[target|label]]` in the body with `label` (or `target`) when `known(target)` is
/// false. The frontmatter is left alone: its links (`supersedes`) still go to check 9.
fn unlink_unknown(content: &str, known: impl Fn(&str) -> bool) -> String {
    let body_at = content
        .strip_prefix("---\n")
        .and_then(|rest| rest.find("\n---").map(|i| i + 4 + 4))
        .unwrap_or(0)
        .min(content.len());
    let (head, mut rest) = content.split_at(body_at);
    let mut out = head.to_owned();
    while let Some(start) = rest.find("[[") {
        let Some(len) = rest[start + 2..].find("]]") else {
            break;
        };
        let inner = &rest[start + 2..start + 2 + len];
        let (target, label) = match inner.split_once('|') {
            Some((t, l)) => (t, l),
            None => (inner, inner),
        };
        let stem = target.split('#').next().unwrap_or("").trim();
        out.push_str(&rest[..start]);
        if !stem.is_empty() && known(stem) {
            out.push_str(&rest[start..start + 4 + len]);
        } else {
            out.push_str(label.trim());
        }
        rest = &rest[start + 4 + len..];
    }
    out.push_str(rest);
    out
}

fn response_violation(message: impl Into<String>) -> Violation {
    Violation {
        check: CHECK_RESPONSE,
        message: message.into(),
    }
}

/// Feedback text for one call: its own violations and the response-level ones.
fn result_text(global: &[Violation], own: &[Violation]) -> String {
    let lines: Vec<String> = global
        .iter()
        .chain(own)
        .map(|v| format!("rejected: 점검 {}: {}", v.check, v.message))
        .collect();
    if lines.is_empty() {
        "ok: 점검 통과".to_owned()
    } else {
        lines.join("\n")
    }
}

/// The file stem of a `/`-separated path: the last part without `.md`.
pub(crate) fn stem_of(path: &str) -> String {
    let file = path.rsplit('/').next().unwrap_or(path);
    file.strip_suffix(".md").unwrap_or(file).to_owned()
}

#[cfg(test)]
mod tests {
    #[test]
    fn unknown_body_links_become_text() {
        let note = "---\nsupersedes: [\"[[gone]]\"]\n---\n# T\nsee [[known]], [[gone|그 결정]], [[x#h]] and [[open\n";
        let out = super::unlink_unknown(note, |t| t == "known");
        assert_eq!(
            out,
            "---\nsupersedes: [\"[[gone]]\"]\n---\n# T\nsee [[known]], 그 결정, x#h and [[open\n"
        );
        assert_eq!(super::unlink_unknown("no fm [[a]]", |_| false), "no fm a");
    }

    use std::collections::VecDeque;
    use std::future::Future;
    use std::sync::Mutex;

    use llm_client::{ChatResponse, Content, LlmError, Role};
    use serde_json::json;

    use super::*;
    use crate::group::GroupKey;
    use crate::index::NoteMeta;
    use crate::input::ChangeRecord;

    const SAMPLE_NOTE: &str = include_str!("../testdata/2026-11-02-source-id-format.md");
    const SAMPLE_PATH: &str = "notes/decision/2026-11-02-source-id-format.md";

    /// Replies are scripted in order. Every request is recorded.
    struct FakeModel {
        replies: Mutex<VecDeque<Result<ChatOutcome, ModelError>>>,
        seen: Mutex<Vec<ChatRequest>>,
    }

    impl FakeModel {
        fn new(replies: Vec<Result<ChatOutcome, ModelError>>) -> Self {
            Self {
                replies: Mutex::new(replies.into()),
                seen: Mutex::new(Vec::new()),
            }
        }

        fn requests(&self) -> Vec<ChatRequest> {
            self.seen.lock().expect("seen lock").clone()
        }
    }

    impl NoteModel for FakeModel {
        fn propose(
            &self,
            req: &ChatRequest,
        ) -> impl Future<Output = Result<ChatOutcome, ModelError>> + Send {
            self.seen.lock().expect("seen lock").push(req.clone());
            let next = self
                .replies
                .lock()
                .expect("replies lock")
                .pop_front()
                .expect("a scripted reply for each call");
            std::future::ready(next)
        }
    }

    /// A response whose tool calls are `(id, name, arguments)`.
    fn calls_reply(calls: &[(&str, &str, String)]) -> Result<ChatOutcome, ModelError> {
        let tool_calls: Vec<_> = calls
            .iter()
            .map(|(id, name, args)| {
                json!({"id": id, "type": "function", "function": {"name": name, "arguments": args}})
            })
            .collect();
        let response: ChatResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {"content": null, "tool_calls": tool_calls},
                "finish_reason": "tool_calls"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))
        .expect("test response JSON is valid");
        Ok(ChatOutcome {
            response,
            remaining_credits: None,
            attempts: 1,
        })
    }

    /// A response with text only and no tool call.
    fn text_reply() -> Result<ChatOutcome, ModelError> {
        let response: ChatResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {"content": "잡담입니다", "tool_calls": null},
                "finish_reason": "stop"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 1}
        }))
        .expect("test response JSON is valid");
        Ok(ChatOutcome {
            response,
            remaining_credits: None,
            attempts: 1,
        })
    }

    fn write_args(path: &str, content: &str) -> String {
        json!({"path": path, "content": content}).to_string()
    }

    fn good_write() -> Result<ChatOutcome, ModelError> {
        calls_reply(&[("c1", "write_note", write_args(SAMPLE_PATH, SAMPLE_NOTE))])
    }

    fn record(source_id: &str, ts: i64) -> ChangeRecord {
        ChangeRecord {
            seq: 1,
            source_id: source_id.to_owned(),
            channel_id: "c1".to_owned(),
            channel_name: "general".to_owned(),
            parent_channel_id: None,
            author_name: "홍".to_owned(),
            ts,
            text: "결정 내용".to_owned(),
            url: String::new(),
            edited_at: None,
            deleted: false,
            batch_id: None,
        }
    }

    fn group_of(source_ids: &[&str]) -> Group {
        Group {
            key: GroupKey {
                source: "discord".to_owned(),
                channel_id: "c1".to_owned(),
            },
            records: source_ids
                .iter()
                .enumerate()
                .map(|(i, id)| record(id, 1_700_000_000 + i as i64))
                .collect(),
        }
    }

    /// A group that holds every source id the sample note cites.
    fn sample_group() -> Group {
        group_of(&[
            "discord:900000000000000101",
            "discord:900000000000000102",
            "discord:900000000000000103",
        ])
    }

    fn tool_texts(req: &ChatRequest) -> Vec<String> {
        req.messages
            .iter()
            .filter(|m| matches!(m.role, Role::Tool))
            .filter_map(|m| match &m.content {
                Some(Content::Text(t)) => Some(t.clone()),
                _ => None,
            })
            .collect()
    }

    async fn run(
        model: &FakeModel,
        group: &Group,
        config: &GenerateConfig,
    ) -> Result<GroupOutcome, GenerateError> {
        let index = WikiIndex::default();
        let deleted = HashSet::new();
        let scope = GroupScope {
            index: &index,
            wiki_root: Path::new("."),
            deleted: &deleted,
        };
        generate_group(
            model,
            "# 규칙",
            group,
            &scope,
            &RunContext {
                extra_stems: StemMap::from([(
                    "2026-11-03-wiki-rules-sync".to_owned(),
                    "notes/topic/2026-11-03-wiki-rules-sync.md".to_owned(),
                )]),
                ..RunContext::default()
            },
            config,
        )
        .await
    }

    #[tokio::test]
    async fn first_try_success_returns_notes() {
        let model = FakeModel::new(vec![good_write()]);
        let out = run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect("valid proposal passes");
        assert_eq!(
            out,
            GroupOutcome::Notes(vec![ProposedNote {
                path: SAMPLE_PATH.to_owned(),
                content: SAMPLE_NOTE.to_owned(),
            }])
        );
        assert_eq!(model.requests().len(), 1);
    }

    #[tokio::test]
    async fn path_written_by_an_earlier_group_in_this_run_is_refused() {
        // An earlier group wrote SAMPLE_PATH. This group proposes the same path. It must be refused,
        // not accepted and then replace the earlier note.
        let model = FakeModel::new(vec![good_write()]);
        let index = WikiIndex::default();
        let deleted = HashSet::new();
        let scope = GroupScope {
            index: &index,
            wiki_root: Path::new("."),
            deleted: &deleted,
        };
        let ctx = RunContext {
            extra_stems: StemMap::from([(stem_of(SAMPLE_PATH), SAMPLE_PATH.to_owned())]),
            ..RunContext::default()
        };
        let config = GenerateConfig {
            max_attempts: 1,
            ..GenerateConfig::default()
        };
        let err = generate_group(&model, "# 규칙", &sample_group(), &scope, &ctx, &config)
            .await
            .unwrap_err();
        match err {
            GenerateError::ValidationFailed { violations, .. } => {
                assert!(violations.iter().any(|v| v.check == 1), "{violations:?}");
            }
            other => panic!("expected a validation failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn note_citing_a_source_deleted_in_this_batch_is_refused() {
        // The group holds 101, but 101 was deleted in this batch. The note cites it, so check 4
        // must refuse it.
        let model = FakeModel::new(vec![good_write()]);
        let index = WikiIndex::default();
        let deleted: HashSet<SourceId> =
            [SourceId::parse("discord:900000000000000101").expect("id")]
                .into_iter()
                .collect();
        let scope = GroupScope {
            index: &index,
            wiki_root: Path::new("."),
            deleted: &deleted,
        };
        let config = GenerateConfig {
            max_attempts: 1,
            ..GenerateConfig::default()
        };
        let err = generate_group(
            &model,
            "# 규칙",
            &sample_group(),
            &scope,
            &RunContext::default(),
            &config,
        )
        .await
        .unwrap_err();
        match err {
            GenerateError::ValidationFailed { violations, .. } => {
                assert!(violations.iter().any(|v| v.check == 4), "{violations:?}");
            }
            other => panic!("expected a validation failure, got {other:?}"),
        }
    }

    #[tokio::test]
    async fn request_has_exactly_two_tools_and_thinking_off() {
        let model = FakeModel::new(vec![good_write()]);
        run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect("valid proposal passes");
        let req = &model.requests()[0];
        let names: Vec<&str> = req.tools.iter().map(|t| t.function.name.as_str()).collect();
        assert_eq!(names, ["write_note", "skip_group"]);
        assert!(!req.chat_template_kwargs.enable_thinking);
        assert_eq!(req.max_tokens, Some(4096));
    }

    #[tokio::test]
    async fn violation_then_success_retries_without_body_in_feedback() {
        let bad = calls_reply(&[(
            "c1",
            "write_note",
            write_args("notes/topic/x.md", "비밀 본문"),
        )]);
        let model = FakeModel::new(vec![bad, good_write()]);
        let out = run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect("second attempt passes");
        assert!(matches!(out, GroupOutcome::Notes(ref n) if n.len() == 1));
        let reqs = model.requests();
        assert_eq!(reqs.len(), 2);
        let texts = tool_texts(&reqs[1]);
        assert!(texts.iter().any(|t| t.starts_with("rejected: 점검 ")));
        assert!(texts.iter().all(|t| !t.contains("비밀 본문")));
        assert!(reqs[1].messages.iter().any(|m| !m.tool_calls.is_empty()));
    }

    #[tokio::test]
    async fn still_failing_after_max_attempts_is_an_error() {
        let bad = || calls_reply(&[("c1", "write_note", write_args("notes/topic/x.md", "x"))]);
        let model = FakeModel::new(vec![bad(), bad(), bad()]);
        let err = run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect_err("never valid");
        match err {
            GenerateError::ValidationFailed {
                attempts,
                violations,
            } => {
                assert_eq!(attempts, 3);
                assert!(!violations.is_empty());
            }
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
        assert_eq!(model.requests().len(), 3);
    }

    #[tokio::test]
    async fn text_only_response_is_a_response_violation() {
        let model = FakeModel::new(vec![text_reply(), good_write()]);
        run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect("retry after text-only reply passes");
        let reqs = model.requests();
        let user_texts: Vec<String> = reqs[1]
            .messages
            .iter()
            .filter(|m| matches!(m.role, Role::User))
            .filter_map(|m| match &m.content {
                Some(Content::Text(t)) => Some(t.clone()),
                _ => None,
            })
            .collect();
        assert!(user_texts.iter().any(|t| t.contains("점검 0")));
    }

    #[tokio::test]
    async fn unknown_tool_is_rejected_then_retried() {
        let unknown = calls_reply(&[("c1", "delete_note", json!({"path": "a"}).to_string())]);
        let model = FakeModel::new(vec![unknown, good_write()]);
        run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect("retry passes");
        let texts = tool_texts(&model.requests()[1]);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("점검 0") && t.contains("unknown tool"))
        );
    }

    #[tokio::test]
    async fn too_many_notes_is_rejected() {
        let two = calls_reply(&[
            ("c1", "write_note", write_args(SAMPLE_PATH, SAMPLE_NOTE)),
            ("c2", "write_note", write_args(SAMPLE_PATH, SAMPLE_NOTE)),
        ]);
        let model = FakeModel::new(vec![two]);
        let config = GenerateConfig {
            max_notes_per_group: 1,
            max_attempts: 1,
            ..GenerateConfig::default()
        };
        let err = run(&model, &sample_group(), &config)
            .await
            .expect_err("over the limit");
        assert!(matches!(
            err,
            GenerateError::ValidationFailed { ref violations, .. }
                if violations.iter().any(|v| v.check == CHECK_RESPONSE)
        ));
    }

    #[tokio::test]
    async fn skip_group_returns_skipped_with_its_reason() {
        let model = FakeModel::new(vec![calls_reply(&[(
            "c1",
            "skip_group",
            json!({"reason": "chitchat"}).to_string(),
        )])]);
        let out = run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect("skip passes");
        assert_eq!(
            out,
            GroupOutcome::Skipped {
                reason: SkipReason::Chitchat
            }
        );
    }

    #[tokio::test]
    async fn skip_with_value_outside_the_list_is_rejected_then_retried() {
        let free_text = calls_reply(&[(
            "c1",
            "skip_group",
            json!({"reason": "잡담입니다"}).to_string(),
        )]);
        let model = FakeModel::new(vec![
            free_text,
            calls_reply(&[(
                "c1",
                "skip_group",
                json!({"reason": "no_durable_info"}).to_string(),
            )]),
        ]);
        let out = run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect("second attempt passes");
        assert_eq!(
            out,
            GroupOutcome::Skipped {
                reason: SkipReason::NoDurableInfo
            }
        );
        let reqs = model.requests();
        assert_eq!(reqs.len(), 2);
        let texts = tool_texts(&reqs[1]);
        assert!(
            texts
                .iter()
                .any(|t| t.contains("점검 0") && !t.contains("잡담입니다"))
        );
    }

    #[tokio::test]
    async fn skip_mixed_with_write_is_rejected() {
        let mixed = calls_reply(&[
            (
                "c1",
                "skip_group",
                json!({"reason": "chitchat"}).to_string(),
            ),
            ("c2", "write_note", write_args(SAMPLE_PATH, SAMPLE_NOTE)),
        ]);
        let model = FakeModel::new(vec![mixed]);
        let config = GenerateConfig {
            max_attempts: 1,
            ..GenerateConfig::default()
        };
        assert!(matches!(
            run(&model, &sample_group(), &config).await,
            Err(GenerateError::ValidationFailed { .. })
        ));
    }

    /// A response cut at `max_tokens`: `finish_reason` is `length`, the tool call is incomplete.
    fn truncated_reply() -> Result<ChatOutcome, ModelError> {
        let response: ChatResponse = serde_json::from_value(json!({
            "choices": [{
                "message": {"content": null, "tool_calls": [{
                    "id": "c1", "type": "function",
                    "function": {"name": "write_note", "arguments": "{\"path\": \"notes/to"}
                }]},
                "finish_reason": "length"
            }],
            "usage": {"prompt_tokens": 1, "completion_tokens": 4096}
        }))
        .expect("test response JSON is valid");
        Ok(ChatOutcome {
            response,
            remaining_credits: None,
            attempts: 1,
        })
    }

    #[tokio::test]
    async fn truncated_response_stops_without_retry() {
        // Three attempts are allowed, but only one reply is scripted: a retry would panic.
        let model = FakeModel::new(vec![truncated_reply()]);
        let err = run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect_err("truncated");
        match err {
            GenerateError::ValidationFailed {
                attempts,
                violations,
            } => {
                assert_eq!(attempts, 1);
                assert_eq!(violations.len(), 1);
                assert_eq!(violations[0].check, CHECK_RESPONSE);
            }
            other => panic!("expected ValidationFailed, got {other:?}"),
        }
        assert_eq!(model.requests().len(), 1);
    }

    #[tokio::test]
    async fn fatal_model_error_stops_without_retry() {
        let model = FakeModel::new(vec![Err(ModelError::Llm(LlmError::QuotaExhausted))]);
        let err = run(&model, &sample_group(), &GenerateConfig::default())
            .await
            .expect_err("quota error");
        assert!(matches!(err, GenerateError::Model(ref e) if e.is_run_fatal()));
        assert_eq!(model.requests().len(), 1);
    }

    #[tokio::test]
    async fn source_outside_group_and_wiki_is_rejected() {
        // The group holds 101 and 102 only, so the sample note's 103 is not allowed.
        let group = group_of(&["discord:900000000000000101", "discord:900000000000000102"]);
        let model = FakeModel::new(vec![good_write()]);
        let config = GenerateConfig {
            max_attempts: 1,
            ..GenerateConfig::default()
        };
        assert!(matches!(
            run(&model, &group, &config).await,
            Err(GenerateError::ValidationFailed { .. })
        ));
    }

    fn indexed(stem: &str, note_type: &str, status: &str, superseded_by: Option<&str>) -> NoteMeta {
        NoteMeta {
            path: format!("notes/{note_type}/{stem}.md"),
            file_stem: stem.to_owned(),
            note_type: note_type.to_owned(),
            status: status.to_owned(),
            title: String::new(),
            updated: String::new(),
            sources: Vec::new(),
            supersedes: Vec::new(),
            superseded_by: superseded_by.map(str::to_owned),
        }
    }

    /// The sample note, changed to supersede the note named `target`.
    fn superseding(target: &str) -> String {
        SAMPLE_NOTE.replace(
            "supersedes: []\n",
            &format!("supersedes:\n  - \"[[{target}]]\"\n"),
        )
    }

    #[tokio::test]
    async fn supersession_of_superseded_note_is_rejected_then_retried() {
        let index = WikiIndex {
            notes: vec![
                indexed("2026-10-01-old-decision", "decision", "active", None),
                indexed(
                    "2026-10-03-replaced",
                    "decision",
                    "superseded",
                    Some("2026-11-30-other"),
                ),
                indexed("2026-11-03-wiki-rules-sync", "topic", "active", None),
            ],
            errors: Vec::new(),
        };
        let bad = calls_reply(&[(
            "c1",
            "write_note",
            write_args(SAMPLE_PATH, &superseding("2026-10-03-replaced")),
        )]);
        let good = calls_reply(&[(
            "c1",
            "write_note",
            write_args(SAMPLE_PATH, &superseding("2026-10-01-old-decision")),
        )]);
        let model = FakeModel::new(vec![bad, good]);

        let deleted = HashSet::new();
        let scope = GroupScope {
            index: &index,
            wiki_root: Path::new("."),
            deleted: &deleted,
        };
        let out = generate_group(
            &model,
            "# 규칙",
            &sample_group(),
            &scope,
            &RunContext::default(),
            &GenerateConfig::default(),
        )
        .await
        .expect("second attempt passes");

        assert!(matches!(out, GroupOutcome::Notes(ref n) if n.len() == 1));
        let reqs = model.requests();
        assert_eq!(reqs.len(), 2);
        assert!(tool_texts(&reqs[1]).iter().any(|t| t.contains("점검 6")));
    }
}
