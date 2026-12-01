//! Origin-local cache evidence from Magpie routing receipts.

use std::{
    collections::HashSet,
    env,
    fs::{self, File},
    io::{BufRead, BufReader},
    path::{Path, PathBuf},
};

use serde_json::Value;
use sha2::{Digest, Sha256};

#[derive(Default)]
pub(super) struct CacheUnknown {
    pairs: HashSet<(String, String)>,
    fingerprint: String,
}

impl CacheUnknown {
    pub(super) fn open() -> Self {
        let directory = env::var_os("SEMON_MAGPIE_ROUTING_DIR")
            .map(PathBuf::from)
            .or_else(|| {
                let config = env::var_os("XDG_CONFIG_HOME")
                    .map(PathBuf::from)
                    .or_else(|| {
                        env::var_os("HOME").map(|home| PathBuf::from(home).join(".config"))
                    })?;
                Some(config.join("magpie/routing"))
            });
        directory.as_deref().map_or_else(Self::default, Self::load)
    }

    pub(super) fn load(directory: &Path) -> Self {
        let Ok(entries) = fs::read_dir(directory) else {
            return Self::default();
        };
        let mut pairs = HashSet::new();
        for entry in entries.flatten() {
            let path = entry.path();
            if path.extension().is_none_or(|ext| ext != "jsonl")
                || !entry.file_type().is_ok_and(|kind| kind.is_file())
            {
                continue;
            }
            let Ok(file) = File::open(path) else {
                continue;
            };
            for bytes in BufReader::new(file).split(b'\n').map_while(Result::ok) {
                let Ok(line) = std::str::from_utf8(&bytes) else {
                    continue;
                };
                if line.contains("\"cache_unknown\"")
                    && let Ok(value) = serde_json::from_str::<Value>(line)
                    && let Some((session, response)) = flagged_pair(&value)
                {
                    pairs.insert((session.to_owned(), response.to_owned()));
                }
            }
        }
        let mut ordered: Vec<_> = pairs.iter().collect();
        ordered.sort_unstable();
        let mut hash = Sha256::new();
        for (session, message) in ordered {
            for id in [session, message] {
                hash.update((id.len() as u64).to_le_bytes());
                hash.update(id.as_bytes());
            }
        }
        let fingerprint = if pairs.is_empty() {
            String::new()
        } else {
            format!("{:x}", hash.finalize())
        };
        Self { pairs, fingerprint }
    }

    pub(super) fn contains(&self, session: &str, message: &str) -> bool {
        !self.pairs.is_empty()
            && self
                .pairs
                .contains(&(session.to_owned(), message.to_owned()))
    }

    pub(super) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

fn flagged_pair(receipt: &Value) -> Option<(&str, &str)> {
    let field = |name: &str| receipt.get(name)?.as_str().filter(|id| !id.is_empty());
    if receipt
        .get("usage")
        .and_then(Value::as_array)
        .is_some_and(|usage| usage.iter().any(cache_unknown))
        && let (Some(session), Some(response)) = (field("session"), field("responseId"))
    {
        Some((session, response))
    } else if cache_unknown(receipt) {
        Some((
            field("session").or_else(|| field("native_session"))?,
            field("response_id")?,
        ))
    } else {
        None
    }
}

fn cache_unknown(value: &Value) -> bool {
    value.get("cache_unknown").and_then(Value::as_bool) == Some(true)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_flagged_receipts_by_exact_session_and_message() {
        let directory = tempfile::tempdir().unwrap();
        fs::write(
            directory.path().join("2026-12-01.jsonl"),
            br#"{"session":"a","responseId":"one","usage":[{},{"cache_unknown":true}]}
{"session":"b","responseId":"one","usage":[{"cache_unknown":false}]}
{"session":"a","responseId":"two","usage":[{"cache_unknown":false}]}
{"session":"a","responseId":"three","usage":[{}]}
{"responseId":"missing-session","usage":[{"cache_unknown":true}]}
{"session":"missing-response","usage":[{"cache_unknown":true}]}
{"session":"bad","responseId":"partial","usage":[{"cache_unknown":true}
"#,
        )
        .unwrap();
        fs::write(
            directory.path().join("usage.jsonl"),
            br#"{"session":"b","response_id":"two","cache_unknown":true}
{"native_session":"c","response_id":"three","cache_unknown":true}
{"session":"b","response_id":"unflagged","cache_unknown":"true"}
{"session":"b","response_id":"","cache_unknown":true}
"#,
        )
        .unwrap();
        fs::write(
            directory.path().join("ignored.json"),
            r#"{"session":"a","response_id":"ignored","cache_unknown":true}"#,
        )
        .unwrap();
        let receipts = CacheUnknown::load(directory.path());
        assert_eq!(receipts.pairs.len(), 3);
        for (session, response) in [("a", "one"), ("b", "two"), ("c", "three")] {
            assert!(receipts.contains(session, response));
        }
        assert!(!receipts.contains("a", "two"));
        assert!(!receipts.contains("b", "one"));
        assert!(
            CacheUnknown::load(&directory.path().join("missing"))
                .pairs
                .is_empty()
        );
    }
}
