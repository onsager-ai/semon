use std::{
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use semon_asi::input::{AntigravityTranscriptKind, AntigravityTranscriptStep};
use serde::Deserialize;

/// The operator selects the local account associated with the configured T3
/// provider instance. The file itself is resolved from the native conversation.
pub struct AntigravityTranscriptSource {
    pub account_root: PathBuf,
    pub conversation_id: Option<String>,
}

#[derive(Deserialize)]
struct NativeStep {
    step_index: i64,
    source: String,
    #[serde(rename = "type")]
    kind: String,
    status: String,
    created_at: String,
    model: Option<String>,
    input_tokens: Option<i64>,
    cache_read_tokens: Option<i64>,
    output_tokens: Option<i64>,
}

impl AntigravityTranscriptSource {
    pub(super) fn validate_account_root(&self) -> io::Result<()> {
        let metadata = std::fs::metadata(&self.account_root).map_err(|error| {
            io::Error::new(
                error.kind(),
                "could not open Antigravity transcript account",
            )
        })?;
        if !metadata.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotADirectory,
                "Antigravity transcript account is not a directory",
            ));
        }
        Ok(())
    }

    pub(super) fn read(&self, conversation_id: &str) -> io::Result<Vec<AntigravityTranscriptStep>> {
        let conversation = Path::new(conversation_id);
        if conversation.file_name() != Some(conversation.as_os_str()) {
            return Err(invalid("invalid conversation ID"));
        }
        let path = self
            .account_root
            .join("antigravity-acp/brain")
            .join(conversation)
            .join(".system_generated/logs/transcript.jsonl");
        let file = crate::read_path::open_input(&path).map_err(|error| {
            io::Error::new(
                error.kind(),
                "could not open canonical Antigravity transcript",
            )
        })?;
        let mut remaining = file.metadata()?.len();
        let mut reader = BufReader::new(file.take(remaining));
        let mut previous = None;
        let mut steps = Vec::new();
        let mut line = Vec::new();
        while remaining > 0 {
            line.clear();
            let count = reader
                .by_ref()
                .take(crate::model::MAX_LINE)
                .read_until(b'\n', &mut line)?;
            if line.last() != Some(&b'\n') {
                return Err(invalid("incomplete or oversized record"));
            }
            remaining -= count as u64;
            // Unrecognized fields, including content, thinking and tool
            // arguments, are skipped by the typed deserializer.
            let native: NativeStep =
                serde_json::from_slice(&line).map_err(|_| invalid("invalid record"))?;
            if native.step_index < 0 || previous.is_some_and(|index| native.step_index <= index) {
                return Err(invalid("step indices must strictly increase"));
            }
            previous = Some(native.step_index);
            let kind = match (
                native.source.as_str(),
                native.kind.as_str(),
                native.status.as_str(),
            ) {
                ("MODEL", "PLANNER_RESPONSE", "DONE") => AntigravityTranscriptKind::PlannerResponse,
                ("SYSTEM", "CHECKPOINT", "DONE") => AntigravityTranscriptKind::Checkpoint,
                _ => continue,
            };
            let observed_at = super::parse_time(Some(&native.created_at))
                .ok_or_else(|| invalid("invalid UTC creation time"))?;
            let executed_model = native.model.filter(|model| {
                kind == AntigravityTranscriptKind::PlannerResponse
                    && !model.is_empty()
                    && model.len() <= 128
                    && model
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
            });
            let counter = |value: Option<i64>| value.filter(|&value| value >= 0);
            steps.push(AntigravityTranscriptStep {
                step_index: native.step_index,
                observed_at: super::utc_ms(observed_at),
                kind,
                executed_model,
                input_tokens: counter(native.input_tokens),
                cache_read_tokens: counter(native.cache_read_tokens),
                output_tokens: counter(native.output_tokens),
            });
        }
        Ok(steps)
    }
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Antigravity transcript: {reason}"),
    )
}
