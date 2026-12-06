//! Origin-local cache evidence from Magpie routing receipts.

use std::{
    collections::{BTreeMap, BTreeSet, HashSet},
    env, fmt,
    fs::{self, File, OpenOptions},
    io::{self, BufRead, BufReader, Read},
    os::unix::fs::OpenOptionsExt,
    path::{Path, PathBuf},
};

use flate2::read::GzDecoder;
use serde::de::{Error, MapAccess, Visitor};
use serde_json::Value;
use sha2::{Digest, Sha256};

pub const MAGPIE_CACHE_RECEIPTS_FILE: &str = "magpie-cache-receipts.json";
pub const MAGPIE_CACHE_RECEIPTS_MAX_BYTES: usize = 4 * 1024 * 1024;
const RECEIPTS_VERSION: u32 = 1;

#[derive(serde::Serialize, serde::Deserialize)]
#[serde(deny_unknown_fields)]
struct ReceiptDocument {
    version: u32,
    #[serde(deserialize_with = "read_document_pairs")]
    pairs: ReceiptPairs,
}

fn read_document_pairs<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<ReceiptPairs, D::Error> {
    struct Pairs;
    impl<'de> Visitor<'de> for Pairs {
        type Value = ReceiptPairs;

        fn expecting(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
            formatter.write_str("an object of Magpie receipt pairs")
        }

        fn visit_map<M: MapAccess<'de>>(self, mut values: M) -> Result<ReceiptPairs, M::Error> {
            let mut pairs = BTreeMap::new();
            while let Some((session, responses)) = values.next_entry()? {
                if pairs.insert(session, responses).is_some() {
                    return Err(M::Error::custom("duplicate Magpie receipt session"));
                }
            }
            Ok(ReceiptPairs(pairs))
        }
    }
    deserializer.deserialize_map(Pairs)
}

impl ReceiptDocument {
    fn parse(bytes: &[u8]) -> Result<Self, String> {
        if bytes.len() > MAGPIE_CACHE_RECEIPTS_MAX_BYTES {
            return Err("Magpie cache receipts exceed the 4 MiB limit".into());
        }
        if bytes.iter().find(|byte| !byte.is_ascii_whitespace()) != Some(&b'{') {
            return Err("invalid Magpie cache receipts JSON".into());
        }
        // Serde errors can echo untrusted input. Keep the error free of IDs
        // and values so it is safe for receivers and clients to log.
        let document: Self =
            serde_json::from_slice(bytes).map_err(|_| "invalid Magpie cache receipts JSON")?;
        if document.version != RECEIPTS_VERSION {
            return Err("unsupported Magpie cache receipts version".into());
        }
        document.validate_pairs()?;
        Ok(document)
    }

    fn validate_pairs(&self) -> Result<(), String> {
        let valid_id = |id: &str| {
            !id.is_empty()
                && id
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
        };
        if self.pairs.0.iter().any(|(session, responses)| {
            !valid_id(session) || responses.is_empty() || responses.iter().any(|id| !valid_id(id))
        }) {
            return Err(
                "Magpie cache receipts require valid, non-empty session and response IDs".into(),
            );
        }
        Ok(())
    }
}

/// Extract the allowlisted pairs from all local Magpie routing receipts.
pub fn local_magpie_cache_receipts() -> Result<(Vec<u8>, String, bool), String> {
    CacheUnknown::open().serialize_receipts()
}

/// Validate a pushed receipt snapshot without exposing its contents in errors.
pub fn validate_magpie_cache_receipts(bytes: &[u8]) -> Result<(), String> {
    ReceiptDocument::parse(bytes).map(drop)
}

#[derive(Default)]
pub(super) struct CacheUnknown {
    pub(super) pairs: ReceiptPairs,
    fingerprint: String,
}

#[derive(Clone, Default, Eq, PartialEq, serde::Serialize, serde::Deserialize)]
#[serde(transparent)]
pub(super) struct ReceiptPairs(BTreeMap<String, BTreeSet<String>>);

impl ReceiptPairs {
    pub(super) fn contains(&self, session: &str, message: &str) -> bool {
        self.0
            .get(session)
            .is_some_and(|responses| responses.contains(message))
    }

    pub(super) fn changed_sessions(&self, previous: Option<&Self>) -> BTreeSet<String> {
        let Some(previous) = previous else {
            return self.0.keys().cloned().collect();
        };
        self.0
            .keys()
            .chain(previous.0.keys())
            .filter(|session| self.0.get(*session) != previous.0.get(*session))
            .cloned()
            .collect()
    }
}

impl CacheUnknown {
    pub(super) fn for_origin(receipt_file: Option<&Path>) -> Self {
        receipt_file.map_or_else(Self::open, Self::load_receipt_file)
    }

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
        let mut pairs = ReceiptPairs::default();
        for entry in entries.flatten() {
            let name = entry.file_name();
            let Some(name) = name.to_str() else {
                continue;
            };
            if !entry.file_type().is_ok_and(|kind| kind.is_file())
                || !(name.ends_with(".jsonl") || name.ends_with(".jsonl.gz"))
            {
                continue;
            }
            let Ok(file) = File::open(entry.path()) else {
                continue;
            };
            let receipts = if name.ends_with(".jsonl.gz") {
                read_pairs(GzDecoder::new(file))
            } else {
                read_pairs(file)
            };
            if let Ok(receipts) = receipts {
                for (session, response) in receipts {
                    pairs.0.entry(session).or_default().insert(response);
                }
            }
        }
        Self::from_pairs(pairs)
    }

    pub(super) fn load_receipt_file(path: &Path) -> Self {
        let read = || -> io::Result<Self> {
            let file = OpenOptions::new()
                .read(true)
                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                .open(path)?;
            if !file.metadata()?.is_file() {
                return Err(io::Error::other(
                    "Magpie cache receipts are not a regular file",
                ));
            }
            let mut bytes = Vec::new();
            file.take((MAGPIE_CACHE_RECEIPTS_MAX_BYTES + 1) as u64)
                .read_to_end(&mut bytes)?;
            let document = ReceiptDocument::parse(&bytes).map_err(io::Error::other)?;
            Ok(Self::from_pairs(document.pairs))
        };
        match read() {
            Ok(receipts) => receipts,
            Err(error) if error.kind() == io::ErrorKind::NotFound => Self::default(),
            Err(error) => {
                eprintln!("semon: cannot read received Magpie cache receipts: {error}");
                Self::default()
            }
        }
    }

    fn serialize_receipts(self) -> Result<(Vec<u8>, String, bool), String> {
        let is_empty = self.pairs.0.is_empty();
        let document = ReceiptDocument {
            version: RECEIPTS_VERSION,
            pairs: self.pairs,
        };
        document.validate_pairs()?;
        let bytes = serde_json::to_vec(&document).map_err(|error| error.to_string())?;
        if bytes.len() > MAGPIE_CACHE_RECEIPTS_MAX_BYTES {
            return Err("Magpie cache receipts exceed the 4 MiB limit".into());
        }
        Ok((bytes, self.fingerprint, is_empty))
    }

    fn from_pairs(pairs: ReceiptPairs) -> Self {
        let mut hash = Sha256::new();
        for (session, responses) in &pairs.0 {
            for response in responses {
                for id in [session, response] {
                    hash.update((id.len() as u64).to_le_bytes());
                    hash.update(id.as_bytes());
                }
            }
        }
        let fingerprint = if pairs.0.is_empty() {
            String::new()
        } else {
            format!("{:x}", hash.finalize())
        };
        Self { pairs, fingerprint }
    }

    pub(super) fn contains(&self, session: &str, message: &str) -> bool {
        self.pairs.contains(session, message)
    }

    pub(super) fn fingerprint(&self) -> &str {
        &self.fingerprint
    }
}

fn read_pairs(reader: impl Read) -> io::Result<HashSet<(String, String)>> {
    let mut pairs = HashSet::new();
    for bytes in BufReader::new(reader).split(b'\n') {
        let bytes = bytes?;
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
    Ok(pairs)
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
            field("response_id").or_else(|| field("responseId"))?,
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
    use std::{
        io::Write,
        time::{SystemTime, UNIX_EPOCH},
    };

    use flate2::{Compression, write::GzEncoder};

    use super::*;

    fn scratch(name: &str) -> PathBuf {
        let path = env::temp_dir().join(format!(
            "semon-magpie-{name}-{}-{}",
            std::process::id(),
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos(),
        ));
        fs::create_dir(&path).unwrap();
        path
    }

    #[test]
    fn reads_flagged_receipts_by_exact_session_and_message() {
        let directory = scratch("routing");
        fs::write(
            directory.join("2026-12-01.jsonl"),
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
            directory.join("usage.jsonl"),
            br#"{"session":"b","response_id":"two","cache_unknown":true}
{"native_session":"c","responseId":"three","cache_unknown":true}
{"session":"b","response_id":"unflagged","cache_unknown":"true"}
{"session":"b","response_id":"","cache_unknown":true}
"#,
        )
        .unwrap();
        fs::write(
            directory.join("ignored.json"),
            r#"{"session":"a","response_id":"ignored","cache_unknown":true}"#,
        )
        .unwrap();
        let receipts = CacheUnknown::load(&directory);
        assert_eq!(receipts.pairs.0.len(), 3);
        for (session, response) in [("a", "one"), ("b", "two"), ("c", "three")] {
            assert!(receipts.contains(session, response));
        }
        assert!(!receipts.contains("a", "two"));
        assert!(!receipts.contains("b", "one"));
        assert!(
            CacheUnknown::load(&directory.join("missing"))
                .pairs
                .0
                .is_empty()
        );
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn gzip_rotation_preserves_receipts_and_rejects_truncated_streams() {
        let directory = scratch("rotation");
        let receipt = b"{\"session\":\"a\",\"response_id\":\"one\",\"cache_unknown\":true}\n";
        let plain = directory.join("2026-11-30.jsonl");
        let gzip = directory.join("2026-11-30.jsonl.gz");
        fs::write(&plain, receipt).unwrap();
        let before = CacheUnknown::load(&directory);

        let mut writer = GzEncoder::new(Vec::new(), Compression::default());
        writer.write_all(receipt).unwrap();
        let compressed = writer.finish().unwrap();
        fs::write(&gzip, &compressed).unwrap();
        fs::remove_file(&plain).unwrap();
        let rotated = CacheUnknown::load(&directory);
        assert!(rotated.contains("a", "one"));
        assert_eq!(rotated.fingerprint(), before.fingerprint());
        let (bytes, fingerprint, empty) = rotated.serialize_receipts().unwrap();
        assert_eq!(bytes, br#"{"version":1,"pairs":{"a":["one"]}}"#);
        assert!(!empty);
        let pushed = directory.join(MAGPIE_CACHE_RECEIPTS_FILE);
        assert!(
            CacheUnknown::load_receipt_file(&pushed)
                .fingerprint()
                .is_empty()
        );
        fs::write(&pushed, bytes).unwrap();
        let received = CacheUnknown::load_receipt_file(&pushed);
        assert_eq!(received.fingerprint(), fingerprint);
        assert!(received.contains("a", "one"));

        fs::write(&gzip, &compressed[..compressed.len() - 4]).unwrap();
        assert!(!CacheUnknown::load(&directory).contains("a", "one"));
        fs::remove_dir_all(directory).unwrap();
    }

    #[test]
    fn pushed_document_rejects_invalid_shapes_and_ids() {
        for invalid in [
            r#"[1,{}]"#,
            r#"{"version":2,"pairs":{}}"#,
            r#"{"version":1,"pairs":{},"metadata":{}}"#,
            r#"{"version":1,"pairs":{"":["response"]}}"#,
            r#"{"version":1,"pairs":{"session":[""]}}"#,
            r#"{"version":1,"pairs":{"session":[]}}"#,
            r#"{"version":1,"pairs":{"session":["some/path"]}}"#,
            r#"{"version":1,"pairs":{"session":[""],"session":["response"]}}"#,
        ] {
            assert!(validate_magpie_cache_receipts(invalid.as_bytes()).is_err());
        }
        validate_magpie_cache_receipts(br#"{"version":1,"pairs":{}}"#).unwrap();
    }
}
