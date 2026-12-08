//! The push protocol's wire forms (docs/push-protocol.md): request and
//! response bodies, standard base64 for the bytes, and the head hash.

pub use semon_sessions::owner_log::{OwnerLogGap, OwnerLogIngestEntry};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

pub const OWNER_LOG_VERSION: u32 = 1;
pub const OWNER_LOG_BATCH_LIMIT: usize = 200;

#[derive(Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerLogPush<E = Vec<OwnerLogIngestEntry>, G = Vec<OwnerLogGap>> {
    pub version: u32,
    pub entries: E,
    pub gaps: G,
}

#[derive(Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct OwnerLogPushResponse {
    pub accepted_entries: usize,
    pub duplicate_entries: usize,
    pub accepted_gaps: usize,
    pub duplicate_gaps: usize,
}
/// How many bytes of a file its head hash covers.
pub const HEAD_BYTES: usize = 4096;
/// The most file bytes one append carries.
pub const CHUNK_BYTES: usize = 4 * 1024 * 1024;

pub(crate) const RECEIVER_REBUILDING: &str = "receiver_rebuilding";

/// `POST <url>/v1/push/append`.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Append {
    /// Optional native Codex relocation; receivers that lack this extension
    /// return an ordinary offset conflict and the sender uses normal transfer.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub relocation: Option<Relocation>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    pub root: String,
    pub path: String,
    /// Version of the sender's redaction rules.
    pub redactor_version: u32,
    pub offset: u64,
    /// SHA-256 (lowercase hex) of the first `min(4096, offset + len)` bytes
    /// the file holds once this append is applied.
    pub head_sha256: String,
    /// The bytes, standard base64 with padding.
    pub bytes: String,
    /// Truncate the file first; `offset` is then 0.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub replace: bool,
}

/// Verified prefix reuse between Codex's two native rollout namespaces.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Relocation {
    pub from_path: String,
    pub native_id: String,
    pub prefix_sha256: String,
}

/// The receiver's answer to an append: 200 with the new length, or 409 with
/// its current length and head hash.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct Length {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<String>,
    pub length: u64,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub head_sha256: Option<String>,
}

pub const T3_TELEMETRY_VERSION: u32 = 1;

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct T3TelemetryPush {
    pub version: u32,
    pub observed_at_ms: i64,
    pub snapshot: semon_asi::projection::t3::Snapshot,
}

impl T3TelemetryPush {
    pub fn validate(&self) -> Result<(), &'static str> {
        if self.version != T3_TELEMETRY_VERSION {
            return Err("unsupported T3 telemetry version");
        }
        if self
            .snapshot
            .threads
            .iter()
            .any(|thread| thread.thread_id.is_empty())
            || self.snapshot.waits.iter().any(|wait| {
                wait.thread_id.is_empty()
                    || wait.request_id.is_empty()
                    || wait.run_id.as_ref().is_some_and(String::is_empty)
            })
            || self
                .snapshot
                .runs
                .iter()
                .any(|run| run.thread_id.is_empty() || run.run_id.is_empty())
        {
            return Err("T3 telemetry contains an empty thread, request, or run ID");
        }
        use semon_asi::projection::t3::{MAX_ETA_EXTRACTS, MAX_PROMPT_TRIAGE, MAX_WB_MESSAGES};

        if self.snapshot.wb_messages.len() > MAX_WB_MESSAGES
            || self.snapshot.wb_messages.iter().any(|row| !row.is_valid())
        {
            return Err("invalid or oversized T3 WB_MSG observations");
        }
        if self.snapshot.eta_extracts.len() > MAX_ETA_EXTRACTS
            || self.snapshot.eta_extracts.iter().any(|row| !row.is_valid())
        {
            return Err("invalid or oversized T3 ETA observations");
        }
        if self.snapshot.prompt_triage.len() > MAX_PROMPT_TRIAGE
            || self
                .snapshot
                .prompt_triage
                .iter()
                .any(|row| !row.is_valid())
        {
            return Err("invalid or oversized T3 prompt triage observations");
        }
        Ok(())
    }
}

/// Optional partial-sync observation, separate from authoritative full facts.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Status {
    pub version: u32,
    pub observation_id: String,
    pub sequence: u64,
    pub observed_at_ms: i64,
    pub phase: SyncPhase,
    pub runtime: semon_sessions::Facts,
    pub inventory_complete: bool,
    pub targets: Vec<SyncTarget>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SyncPhase {
    #[default]
    Syncing,
    UpToDate,
    WaitingToRetry,
    Paused,
    StorageFull,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub struct SyncTarget {
    pub root: String,
    pub path: String,
    pub generation: String,
    pub target_bytes: u64,
    /// Only acknowledged complete redaction batches, with generation echoed.
    pub acked_bytes: u64,
    pub head_sha256: String,
}

pub const MAX_STATUS_TARGETS: usize = 4096;

/// Content-free identifiers, generated without reading credentials.
pub(crate) fn new_generation() -> Result<String, String> {
    let mut bytes = [0; 16];
    getrandom::fill(&mut bytes).map_err(|_| "the system's random source failed".to_owned())?;
    Ok(hex::encode(bytes))
}

pub fn is_generation(text: &str) -> bool {
    text.len() == 32
        && text
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// The head hash of a file whose first bytes are `prefix` (only the first
/// [`HEAD_BYTES`] count).
pub fn head_sha256(prefix: &[u8]) -> String {
    sha256_hex(&prefix[..prefix.len().min(HEAD_BYTES)])
}

const ALPHABET: &[u8; 64] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";

pub fn base64_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len().div_ceil(3) * 4);
    for chunk in bytes.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for index in 0..4 {
            if index <= chunk.len() {
                out.push(ALPHABET[((n >> (18 - 6 * index)) & 63) as usize] as char);
            } else {
                out.push('=');
            }
        }
    }
    out
}

pub fn base64_decode(text: &str) -> Option<Vec<u8>> {
    let bytes = text.as_bytes();
    if !bytes.len().is_multiple_of(4) {
        return None;
    }
    let value = |byte: u8| -> Option<u32> {
        let sextet = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'+' => 62,
            b'/' => 63,
            _ => return None,
        };
        Some(u32::from(sextet))
    };
    let mut out = Vec::with_capacity(bytes.len() / 4 * 3);
    for (index, chunk) in bytes.chunks(4).enumerate() {
        let last = index == bytes.len() / 4 - 1;
        let pad = chunk.iter().rev().take_while(|byte| **byte == b'=').count();
        if pad > 2 || (pad > 0 && !last) {
            return None;
        }
        let mut n = 0;
        for byte in &chunk[..4 - pad] {
            n = (n << 6) | value(*byte)?;
        }
        n <<= 6 * pad as u32;
        let decoded = [(n >> 16) as u8, (n >> 8) as u8, n as u8];
        out.extend_from_slice(&decoded[..3 - pad]);
    }
    Some(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn append_requires_and_round_trips_redactor_version() {
        let request = Append {
            relocation: None,
            generation: None,
            root: "claude".into(),
            path: "projects/test.jsonl".into(),
            redactor_version: crate::redact::VERSION,
            offset: 0,
            head_sha256: head_sha256(b""),
            bytes: String::new(),
            replace: false,
        };
        let mut value = serde_json::to_value(&request).unwrap();
        assert_eq!(
            serde_json::from_value::<Append>(value.clone()).unwrap(),
            request
        );
        value.as_object_mut().unwrap().remove("redactor_version");
        assert!(serde_json::from_value::<Append>(value).is_err());
    }

    #[test]
    fn base64_round_trips_and_matches_the_standard() {
        for (raw, encoded) in [
            (&b""[..], ""),
            (b"f", "Zg=="),
            (b"fo", "Zm8="),
            (b"foo", "Zm9v"),
            (b"foob", "Zm9vYg=="),
            (b"fooba", "Zm9vYmE="),
            (b"foobar", "Zm9vYmFy"),
        ] {
            assert_eq!(base64_encode(raw), encoded);
            assert_eq!(base64_decode(encoded).unwrap(), raw);
        }
        let all: Vec<u8> = (0..=255).collect();
        assert_eq!(base64_decode(&base64_encode(&all)).unwrap(), all);
        for bad in ["Zg=", "Zg==Zg==", "Z===", "Zm9v!A==", "===="] {
            assert!(base64_decode(bad).is_none(), "{bad}");
        }
    }
}

pub use semon_asi::antigravity_telemetry::{
    Run as AntigravityRun, Step as AntigravityStep, Timestamp as AntigravityTimestamp,
};

pub const ANTIGRAVITY_TELEMETRY_VERSION: u32 = 1;

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AntigravityTelemetryPush {
    pub version: u32,
    pub watermark: AntigravityTimestamp,
    pub runs: Vec<AntigravityRun>,
    pub transcript_steps: Vec<AntigravityStep>,
}

impl AntigravityTelemetryPush {
    pub(crate) fn is_valid(&self) -> bool {
        self.version == ANTIGRAVITY_TELEMETRY_VERSION
            && self.runs.iter().all(AntigravityRun::is_valid)
            && self.transcript_steps.iter().all(AntigravityStep::is_valid)
    }
}

#[derive(Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case", deny_unknown_fields)]
pub enum RejectedAntigravityRow {
    Run {
        run_id: String,
    },
    TranscriptStep {
        session_uid: String,
        step_index: i64,
    },
}

#[derive(Debug, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AntigravityTelemetryAck {
    pub watermark: AntigravityTimestamp,
    pub rejected: Vec<RejectedAntigravityRow>,
}
