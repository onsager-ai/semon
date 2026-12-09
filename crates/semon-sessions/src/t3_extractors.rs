//! Deterministic extraction over one borrowed T3 message at a time.

use std::{
    collections::{HashMap, HashSet},
    fs::{File, OpenOptions},
    io::{self, Read},
    path::Path,
};

use rusqlite::{Row, params_from_iter};
use semon_asi::projection::t3::{EtaExtract, valid_token};
use serde::Serialize;

use crate::t3_telemetry::{open_source, required_time, source_error};

pub(crate) mod eta;

const MAX_IDS_BYTES: usize = 1024 * 1024;
const MAX_IDS: usize = 10_000;
const EVAL_BATCH_SIZE: usize = 200;

// Both predicates (ingest and eval) project only borrowed text and sender
// metadata out of the payload. Older projections may have only search_text.
pub(crate) const MESSAGE_COLUMNS: &str = "
    m.message_id, m.thread_id, m.created_at,
    coalesce(
        CASE WHEN json_type(m.payload_json, '$.text') = 'text'
             THEN nullif(m.payload_json ->> '$.text', '') END,
        m.search_text, ''
    ),
    CASE WHEN json_type(m.payload_json, '$.senderThreadId') = 'text'
         THEN m.payload_json ->> '$.senderThreadId' END,
    CASE WHEN json_type(m.payload_json, '$.linkedSender.threadId') = 'text'
         THEN m.payload_json ->> '$.linkedSender.threadId' END";

pub(crate) struct MessageContext<'a> {
    pub message_id: &'a str,
    pub thread_id: &'a str,
    pub observed_at: i64,
    pub body: &'a str,
}

impl<'a> MessageContext<'a> {
    pub fn read(row: &'a Row<'_>) -> rusqlite::Result<Self> {
        Ok(Self {
            message_id: text(row, 0)?,
            thread_id: text(row, 1)?,
            observed_at: required_time(row, 2)?,
            body: text(row, 3)?,
        })
    }

    pub fn valid_ids(&self) -> bool {
        valid_token(self.message_id) && valid_token(self.thread_id)
    }
}

pub(crate) fn text<'a>(row: &'a Row<'_>, column: usize) -> rusqlite::Result<&'a str> {
    row.get_ref(column)?
        .as_str()
        .map_err(|_| rusqlite::Error::InvalidQuery)
}

pub(crate) trait Extractor {
    type Prediction;

    fn name(&self) -> &'static str;
    fn version(&self) -> &'static str;
    fn gate(&self, body: &str) -> bool;
    fn parse(&self, message: &MessageContext<'_>) -> Option<Self::Prediction>;
    // Available to a future fallback caller. Ingest and eval are deterministic.
    #[allow(dead_code)]
    fn redact_for_fallback(&self, body: &str) -> Option<String>;

    fn join(&self, message: &MessageContext<'_>) -> Option<Self::Prediction> {
        (message.valid_ids() && self.gate(message.body))
            .then(|| self.parse(message))
            .flatten()
    }
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Evaluation {
    schema: &'static str,
    extractor: &'static str,
    version: &'static str,
    predictions: Vec<EvalPrediction<EtaExtract>>,
    missing_ids: Vec<String>,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct EvalPrediction<T> {
    message_id: String,
    prediction: Option<T>,
}

pub fn eval_extractor(db_path: &Path, ids_path: &Path) -> io::Result<Evaluation> {
    let ids = read_ids(ids_path)?;
    let extractor = eta::EtaExtractor;
    let db = open_source(db_path).map_err(|error| source_error("T3 extractor", error))?;
    let mut found = HashMap::new();
    let result = (|| -> rusqlite::Result<()> {
        for batch in ids.chunks(EVAL_BATCH_SIZE) {
            let parameters = vec!["?"; batch.len()].join(", ");
            let sql = format!(
                "SELECT {MESSAGE_COLUMNS} FROM orchestration_v2_projection_messages m
                    WHERE m.message_id IN ({parameters})"
            );
            let mut statement = db.prepare(&sql)?;
            let mut rows = statement.query(params_from_iter(batch))?;
            while let Some(row) = rows.next()? {
                let message = MessageContext::read(row)?;
                found.insert(message.message_id.to_owned(), extractor.join(&message));
            }
        }
        Ok(())
    })();
    result.map_err(|error| source_error("T3 extractor", error))?;

    let mut predictions = Vec::new();
    let mut missing_ids = Vec::new();
    for id in ids {
        match found.remove(&id) {
            Some(prediction) => predictions.push(EvalPrediction {
                message_id: id,
                prediction,
            }),
            None => missing_ids.push(id),
        }
    }
    Ok(Evaluation {
        schema: "semon-eval-extractor/v1",
        extractor: extractor.name(),
        version: extractor.version(),
        predictions,
        missing_ids,
    })
}

fn read_ids(path: &Path) -> io::Result<Vec<String>> {
    let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
    let file = open_regular(path)?;
    if file.metadata()?.len() > MAX_IDS_BYTES as u64 {
        return Err(invalid("extractor ID file exceeds 1 MiB"));
    }
    let mut contents = String::new();
    file.take(MAX_IDS_BYTES as u64 + 1)
        .read_to_string(&mut contents)?;
    if contents.len() > MAX_IDS_BYTES {
        return Err(invalid("extractor ID file exceeds 1 MiB"));
    }
    let mut seen = HashSet::new();
    let mut ids = Vec::new();
    for (index, id) in contents
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .enumerate()
    {
        if index == MAX_IDS {
            return Err(invalid("extractor ID file exceeds 10,000 IDs"));
        }
        if !valid_token(id) {
            return Err(invalid(
                "extractor ID must be a non-empty token of at most 160 bytes",
            ));
        }
        if seen.insert(id) {
            ids.push(id.to_owned());
        }
    }
    Ok(ids)
}

pub(crate) fn open_regular(path: &Path) -> io::Result<File> {
    let mut options = OpenOptions::new();
    options.read(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK);
    }
    let file = options.open(path)?;
    if !file.metadata()?.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "expected a regular file",
        ));
    }
    Ok(file)
}
