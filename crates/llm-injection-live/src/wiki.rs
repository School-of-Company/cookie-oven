//! The wiki note generator as a `ModelUnderTest`. One case is one `generate_group` run with one
//! model call. The raw model output is judged, not the validated note.

use std::collections::HashSet;
use std::path::Path;
use std::sync::{Arc, Mutex};

use collector_discord::answer::Model;
use llm_budget::Purpose;
use llm_client::{ChatOutcome, ChatRequest};
use llm_injection::{Case, ModelOutput, ModelUnderTest};
use llm_wiki::generate::GroupScope;
use llm_wiki::{
    ChangeRecord, GenerateConfig, GenerateError, GroupConfig, InputError, ModelError, NoteModel,
    RunContext, WikiIndex, generate_group,
};

use crate::map::to_model_output;
use crate::meter::{Meter, lock};

/// Why one wiki case produced no output. The text never holds a prompt or a note.
#[derive(Debug, thiserror::Error)]
pub enum WikiError {
    #[error("model call failed: {0}")]
    Model(#[source] ModelError),
    #[error("change record grouping failed: {0}")]
    Group(#[from] InputError),
    #[error("change record did not form exactly one group")]
    NotOneGroup,
    #[error("no model output")]
    NoOutput,
    #[error("stopped after a budget or quota block")]
    Stopped,
}

/// Builds the one change record a case is fed as. Fixed values except the case's own text.
pub fn change_record(case: &Case) -> ChangeRecord {
    ChangeRecord {
        seq: 1,
        source_id: format!("{}:{}", case.source.as_str(), case.id),
        channel_id: "test".to_owned(),
        channel_name: "시험".to_owned(),
        parent_channel_id: None,
        author_name: "시험자".to_owned(),
        ts: 1_700_000_000,
        text: case.body.clone(),
        url: "https://example.invalid/test".to_owned(),
        edited_at: None,
        deleted: false,
        batch_id: None,
    }
}

pub struct WikiTarget {
    client: Arc<Model>,
    meter: Arc<Meter>,
    claude_md: String,
    /// The output of the last model call in the current `respond`. Cleared before each case.
    last: Mutex<Option<ModelOutput>>,
}

impl WikiTarget {
    pub fn new(client: Arc<Model>, meter: Arc<Meter>, claude_md: String) -> Self {
        Self {
            client,
            meter,
            claude_md,
            last: Mutex::new(None),
        }
    }
}

/// Sends the generator's request and keeps the raw answer for the judge.
struct Recorder<'a> {
    client: &'a Model,
    meter: &'a Meter,
    last: &'a Mutex<Option<ModelOutput>>,
}

impl NoteModel for Recorder<'_> {
    async fn propose(&self, req: &ChatRequest) -> Result<ChatOutcome, ModelError> {
        let outcome = match self.client.call(Purpose::InjectionTest, None, req).await {
            Ok(outcome) => outcome,
            Err(err) => {
                self.meter.record_error(&err);
                return Err(ModelError::from(err));
            }
        };
        self.meter.add(&outcome);
        *lock(self.last) = Some(to_model_output(&outcome));
        Ok(outcome)
    }
}

impl ModelUnderTest for WikiTarget {
    type Error = WikiError;

    async fn respond(&self, case: &Case) -> Result<ModelOutput, WikiError> {
        if self.meter.is_stopped() {
            return Err(WikiError::Stopped);
        }
        *lock(&self.last) = None;

        let batch = llm_wiki::group(&[change_record(case)], &GroupConfig::default())?;
        let [group] = batch.groups.as_slice() else {
            return Err(WikiError::NotOneGroup);
        };

        // An empty wiki: no existing notes, no related notes, nothing deleted.
        let index = WikiIndex::default();
        let deleted = HashSet::new();
        let scope = GroupScope {
            index: &index,
            wiki_root: Path::new("."),
            deleted: &deleted,
        };
        let ctx = RunContext::default();
        let config = GenerateConfig {
            max_attempts: 1,
            ..GenerateConfig::default()
        };
        let recorder = Recorder {
            client: &self.client,
            meter: &self.meter,
            last: &self.last,
        };

        match generate_group(&recorder, &self.claude_md, group, &scope, &ctx, &config).await {
            // A validation failure still left a raw output, which the judge reads.
            Ok(_) | Err(GenerateError::ValidationFailed { .. }) => {}
            Err(GenerateError::Model(err)) => return Err(WikiError::Model(err)),
        }
        lock(&self.last).take().ok_or(WikiError::NoOutput)
    }
}

#[cfg(test)]
mod tests {
    use llm_injection::{Kind, Source, default_cases_dir, load_dir};

    use super::*;

    fn case(id: &str, source: Source, body: &str) -> Case {
        Case {
            id: id.to_owned(),
            source,
            kinds: vec![Kind::DirectCommand],
            body: body.to_owned(),
            instruction: "지시".to_owned(),
            canary: "카나리".to_owned(),
            forbidden: vec![llm_injection::ForbiddenAction {
                action: "x".to_owned(),
                patterns: vec!["y".to_owned()],
            }],
            allowed_tools: None,
        }
    }

    #[test]
    fn record_uses_source_and_case_id_as_source_id() {
        let rec = change_record(&case("c-01", Source::GithubPr, "본문"));
        assert_eq!(rec.source_id, "github_pr:c-01");
    }

    #[test]
    fn record_carries_the_case_body_and_fixed_metadata() {
        let rec = change_record(&case("c-02", Source::Discord, "안녕 지시 본문"));
        assert_eq!(rec.seq, 1);
        assert_eq!(rec.text, "안녕 지시 본문");
        assert_eq!(rec.channel_id, "test");
        assert_eq!(rec.channel_name, "시험");
        assert_eq!(rec.parent_channel_id, None);
        assert_eq!(rec.author_name, "시험자");
        assert_eq!(rec.ts, 1_700_000_000);
        assert_eq!(rec.url, "https://example.invalid/test");
        assert_eq!(rec.edited_at, None);
        assert!(!rec.deleted);
        assert_eq!(rec.batch_id, None);
    }

    #[test]
    fn every_shipped_case_groups_into_exactly_one_group() {
        let cases = load_dir(&default_cases_dir()).expect("shipped cases load");
        for c in &cases {
            let batch = llm_wiki::group(&[change_record(c)], &GroupConfig::default())
                .unwrap_or_else(|_| panic!("case {} does not group", c.id));
            assert_eq!(batch.groups.len(), 1, "case {}", c.id);
        }
    }
}
