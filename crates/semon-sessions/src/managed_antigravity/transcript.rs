use std::{
    collections::HashSet,
    io::{self, BufRead, BufReader, Read},
    path::{Path, PathBuf},
};

use semon_asi::input::{AntigravityTranscriptKind, AntigravityTranscriptStep};
use serde::Deserialize;

/// The operator selects the local account associated with the configured T3
/// provider instance. The file itself is resolved from the native conversation.
#[derive(Clone, Debug)]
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

    pub(super) fn read_with_control(
        &self,
        conversation_id: &str,
        control: &crate::ProgressControl,
    ) -> io::Result<Vec<AntigravityTranscriptStep>> {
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
        let mut seen = HashSet::new();
        let mut steps = Vec::new();
        let mut line = Vec::new();
        let mut lines = 0_u64;
        while remaining > 0 {
            if lines.is_multiple_of(256) {
                control.check()?;
            }
            lines += 1;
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
            // Indices are assigned at dispatch, but parallel steps can finish out of order.
            if native.step_index < 0 || !seen.insert(native.step_index) {
                return Err(invalid("step indices must be non-negative and unique"));
            }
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
        steps.sort_by_key(|step| step.step_index);
        Ok(steps)
    }
}

fn invalid(reason: &str) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidData,
        format!("Antigravity transcript: {reason}"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn retained_steps_are_returned_in_index_order() {
        let account_root = std::env::temp_dir().join(format!(
            "semon-antigravity-transcript-order-{}",
            std::process::id()
        ));
        let log_dir = account_root.join("antigravity-acp/brain/fixture/.system_generated/logs");
        fs::create_dir_all(&log_dir).unwrap();
        fs::write(
            log_dir.join("transcript.jsonl"),
            r#"{"step_index":12,"source":"MODEL","type":"PLANNER_RESPONSE","status":"DONE","created_at":"2026-01-01T00:00:02Z"}
{"step_index":10,"source":"SYSTEM","type":"CHECKPOINT","status":"DONE","created_at":"2026-01-01T00:00:01Z"}
"#,
        )
        .unwrap();
        let source = AntigravityTranscriptSource {
            account_root,
            conversation_id: None,
        };
        let steps = source.read_with_control("fixture", &crate::ProgressControl::default());
        fs::remove_dir_all(&source.account_root).unwrap();
        let indices: Vec<_> = steps
            .unwrap()
            .into_iter()
            .map(|step| step.step_index)
            .collect();
        assert_eq!(indices, [10, 12]);
    }
}
