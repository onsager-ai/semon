//! Typed metadata shared by the local projection and the push protocol.

use chrono::{DateTime, SecondsFormat, Utc};
use serde::{Deserialize, Serialize};

use crate::{
    input::{
        AntigravityTranscriptKind, AntigravityTranscriptStep, ManagedRun, encode_component,
        pricing_model_alias,
    },
    projection::{Cell, Row},
};

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct Timestamp(DateTime<Utc>);

impl Timestamp {
    pub fn from_ms(ms: i64) -> Self {
        Self(DateTime::from_timestamp_millis(ms).expect("valid UTC milliseconds"))
    }

    pub fn millis(self) -> i64 {
        self.0.timestamp_millis()
    }
}

impl TryFrom<String> for Timestamp {
    type Error = &'static str;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        let date = DateTime::parse_from_rfc3339(&value).map_err(|_| "invalid UTC timestamp")?;
        if date.offset().local_minus_utc() != 0 {
            return Err("timestamp must be UTC");
        }
        Ok(Self(date.to_utc()))
    }
}

impl From<Timestamp> for String {
    fn from(time: Timestamp) -> Self {
        time.0.to_rfc3339_opts(SecondsFormat::AutoSi, true)
    }
}

// Require explicit nulls for nullable wire columns.
fn nullable<'de, D: serde::Deserializer<'de>, T: Deserialize<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    Option::deserialize(deserializer)
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Run {
    pub session_uid: String,
    pub run_id: String,
    pub thread_id: String,
    pub provider_instance_id: String,
    #[serde(deserialize_with = "nullable")]
    pub started_at: Option<Timestamp>,
    #[serde(deserialize_with = "nullable")]
    pub ended_at: Option<Timestamp>,
    #[serde(deserialize_with = "nullable")]
    pub duration_ms: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    pub selected_model: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub turn_uid: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub executed_model: Option<String>,
    pub updated_at: Timestamp,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum StepKind {
    PlannerResponse,
    Checkpoint,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Step {
    pub session_uid: String,
    pub step_index: i64,
    pub observed_at: Timestamp,
    pub step_kind: StepKind,
    #[serde(deserialize_with = "nullable")]
    pub executed_model: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub input_tokens: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    pub cache_read_tokens: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    pub output_tokens: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    pub cache_write_tokens: Option<i64>,
    #[serde(deserialize_with = "nullable")]
    pub reasoning_tokens: Option<i64>,
    pub provider: String,
    #[serde(deserialize_with = "nullable")]
    pub model_alias: Option<String>,
    #[serde(deserialize_with = "nullable")]
    pub speed: Option<String>,
    pub service_tier: String,
    #[serde(deserialize_with = "nullable")]
    pub prompt_size_tokens: Option<i64>,
}

#[derive(Clone, Debug, Default)]
pub struct Rows {
    pub runs: Vec<Run>,
    pub transcript_steps: Vec<Step>,
}

fn label(value: &str) -> bool {
    !value.trim().is_empty() && !value.chars().any(char::is_control)
}

fn session_uid(value: &str) -> bool {
    value
        .split_once("/antigravity/")
        .is_some_and(|(origin, id)| {
            label(origin) && label(id) && !origin.contains('/') && !id.contains('/')
        })
}

impl Run {
    pub fn is_valid(&self) -> bool {
        session_uid(&self.session_uid)
            && [&self.run_id, &self.thread_id, &self.provider_instance_id]
                .into_iter()
                .all(|value| label(value))
            && [&self.selected_model, &self.executed_model]
                .into_iter()
                .flatten()
                .all(|value| label(value))
            && self.turn_uid.as_deref().is_none_or(|turn| {
                turn.strip_prefix(&self.session_uid)
                    .and_then(|suffix| suffix.strip_prefix("/t/"))
                    .is_some_and(|suffix| label(suffix) && !suffix.contains('/'))
            })
            && self.duration_ms.is_none_or(|duration| {
                self.started_at
                    .zip(self.ended_at)
                    .is_some_and(|(start, end)| duration >= 0 && end >= start)
            })
    }

    pub fn from_native(uid: &str, run: &ManagedRun, updated_at: Timestamp) -> Self {
        let (turn_uid, executed_model) = match run.turns.as_slice() {
            [turn] => (
                Some(format!(
                    "{uid}/t/{}",
                    encode_component(&turn.provider_turn_id)
                )),
                turn.executed_model.clone(),
            ),
            _ => (None, None),
        };
        Self {
            session_uid: uid.to_owned(),
            run_id: run.run_id.clone(),
            thread_id: run.thread_id.clone(),
            provider_instance_id: run.provider_instance_id.clone(),
            started_at: run.timing.started_at.map(Timestamp::from_ms),
            ended_at: run.timing.ended_at.map(Timestamp::from_ms),
            duration_ms: run.timing.duration_ms,
            selected_model: run.selected_model.clone(),
            turn_uid,
            executed_model,
            updated_at,
        }
    }

    pub(crate) fn row(&self) -> Row {
        [
            ("session_uid", text(&self.session_uid)),
            ("run_id", text(&self.run_id)),
            ("thread_id", text(&self.thread_id)),
            ("provider_instance_id", text(&self.provider_instance_id)),
            (
                "started_at",
                Cell::Timestamp(self.started_at.map(Timestamp::millis)),
            ),
            (
                "ended_at",
                Cell::Timestamp(self.ended_at.map(Timestamp::millis)),
            ),
            ("duration_ms", Cell::Integer(self.duration_ms)),
            ("selected_model", Cell::Text(self.selected_model.clone())),
            ("turn_uid", Cell::Text(self.turn_uid.clone())),
            ("executed_model", Cell::Text(self.executed_model.clone())),
        ]
        .into()
    }
}

impl Step {
    pub fn is_valid(&self) -> bool {
        session_uid(&self.session_uid)
            && self.step_index >= 0
            && label(&self.provider)
            && label(&self.service_tier)
            && [&self.executed_model, &self.model_alias, &self.speed]
                .into_iter()
                .flatten()
                .all(|value| label(value))
            && [
                self.input_tokens,
                self.cache_read_tokens,
                self.output_tokens,
                self.cache_write_tokens,
                self.reasoning_tokens,
                self.prompt_size_tokens,
            ]
            .into_iter()
            .flatten()
            .all(|value| value >= 0)
    }

    pub fn from_native(uid: &str, step: &AntigravityTranscriptStep) -> Self {
        Self {
            session_uid: uid.to_owned(),
            step_index: step.step_index,
            observed_at: Timestamp::from_ms(step.observed_at),
            step_kind: match step.kind {
                AntigravityTranscriptKind::PlannerResponse => StepKind::PlannerResponse,
                AntigravityTranscriptKind::Checkpoint => StepKind::Checkpoint,
            },
            executed_model: step.executed_model.clone(),
            input_tokens: step.input_tokens,
            cache_read_tokens: step.cache_read_tokens,
            output_tokens: step.output_tokens,
            cache_write_tokens: None,
            reasoning_tokens: None,
            provider: "google".into(),
            model_alias: step
                .executed_model
                .as_deref()
                .map(pricing_model_alias)
                .map(str::to_owned),
            speed: None,
            service_tier: "standard".into(),
            prompt_size_tokens: step
                .input_tokens
                .zip(step.cache_read_tokens)
                .and_then(|(input, cached)| input.checked_add(cached)),
        }
    }

    pub(crate) fn row(&self) -> Row {
        [
            ("session_uid", text(&self.session_uid)),
            ("step_index", Cell::Integer(Some(self.step_index))),
            (
                "observed_at",
                Cell::Timestamp(Some(self.observed_at.millis())),
            ),
            (
                "step_kind",
                text(match self.step_kind {
                    StepKind::PlannerResponse => "planner_response",
                    StepKind::Checkpoint => "checkpoint",
                }),
            ),
            ("executed_model", Cell::Text(self.executed_model.clone())),
            ("input_tokens", Cell::Integer(self.input_tokens)),
            ("cache_read_tokens", Cell::Integer(self.cache_read_tokens)),
            ("output_tokens", Cell::Integer(self.output_tokens)),
            ("cache_write_tokens", Cell::Integer(self.cache_write_tokens)),
            ("reasoning_tokens", Cell::Integer(self.reasoning_tokens)),
            ("provider", text(&self.provider)),
            ("model_alias", Cell::Text(self.model_alias.clone())),
            ("speed", Cell::Text(self.speed.clone())),
            ("service_tier", text(&self.service_tier)),
            ("prompt_size_tokens", Cell::Integer(self.prompt_size_tokens)),
        ]
        .into()
    }
}

fn text(value: &str) -> Cell {
    Cell::Text(Some(value.to_owned()))
}
