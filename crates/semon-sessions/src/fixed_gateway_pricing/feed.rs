//! Origin-local metadata from the authorized prospective Magpie feed.
use std::{
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::Path,
    time::{Duration, Instant, SystemTime},
};

use chrono::DateTime;
use reqwest::{blocking::Client, header};
use rusqlite::{Connection, OpenFlags, OptionalExtension, TransactionBehavior, params};
use serde::{Deserialize, Deserializer, Serialize, de::IgnoredAny};
use sha2::{Digest, Sha256};

const ORIGIN: &str = "https://onsager-magpie.fly.dev";
const SOURCE: &str = "fly:onsager-magpie";
const REQUESTS: &str = "/v1/magpie/usage/requests";
const PAGE_ROWS: usize = 100;
pub(crate) const NS_PER_MS: i64 = 1_000_000;
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS checkpoint (
  source TEXT PRIMARY KEY, cutoff INTEGER NOT NULL, cursor TEXT NOT NULL,
  revision INTEGER NOT NULL, refused TEXT, has_more INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS observation (
  id TEXT PRIMARY KEY, seq INTEGER NOT NULL, deleted INTEGER NOT NULL,
  native_session TEXT, response TEXT, route INTEGER, evidence TEXT
) STRICT;
CREATE INDEX IF NOT EXISTS active_pair ON observation(native_session,response) WHERE NOT deleted;
CREATE INDEX IF NOT EXISTS active_route ON observation(route) WHERE NOT deleted;
";

pub(crate) fn fixed_model(route: &str) -> Option<&str> {
    let model = route.strip_prefix("onsager/codex/")?;
    let rest = model.strip_prefix("gpt-6")?;
    (rest.starts_with(['.', '-'])
        && model.len() <= 80
        && model.bytes().all(|byte| {
            byte.is_ascii_lowercase() || byte.is_ascii_digit() || matches!(byte, b'.' | b'-')
        }))
    .then_some(model)
}

pub(crate) fn read(index: &Path, map: &Path, credential: &Path) -> io::Result<(Mapping, Evidence)> {
    let mapping = Mapping::read(&limited(File::open(map)?, 1024 * 1024)?)?;
    let credential = authorization(credential)?;
    let client = Client::builder()
        .redirect(reqwest::redirect::Policy::none())
        .no_proxy()
        .connect_timeout(Duration::from_secs(10))
        .timeout(Duration::from_secs(30))
        .build()
        .map_err(|_| invalid("could not configure the HTTPS client"))?;
    let deadline = Instant::now() + Duration::from_secs(90);
    sync(index, now_ns, |cursor| {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(invalid("feed drain timed out; rerun to resume its cursor"));
        }
        let response = client
            .get(format!("{ORIGIN}{REQUESTS}"))
            .query(&[("cursor", cursor), ("via", "through"), ("limit", "100")])
            .header(header::AUTHORIZATION, credential.clone())
            .timeout(remaining.min(Duration::from_secs(30)))
            .send()
            .map_err(|_| invalid("request failed"))?;
        let status = response.status();
        let body = limited(response, 4 * 1024 * 1024)?;
        if !status.is_success() {
            return Ok(Reply::Refused(Refusal::from_body(&body)));
        }
        let page = serde_json::from_slice(&body).map_err(|_| invalid("invalid feed page"))?;
        Ok(Reply::Page(page))
    })?;
    Ok((mapping, Evidence::open(index)?))
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::other(format!("Magpie: {message}"))
}

fn limited(reader: impl Read, limit: u64) -> io::Result<Vec<u8>> {
    let mut bytes = Vec::new();
    reader
        .take(limit + 1)
        .read_to_end(&mut bytes)
        .map_err(|_| invalid("could not read input"))?;
    if bytes.len() as u64 > limit {
        return Err(invalid("input exceeds size limit"));
    }
    Ok(bytes)
}

fn owned(metadata: &fs::Metadata, mode: u32) -> bool {
    // SAFETY: geteuid has no arguments or memory preconditions.
    metadata.uid() == unsafe { libc::geteuid() } && metadata.mode() & 0o7777 == mode
}

fn authorization(path: &Path) -> io::Result<header::HeaderValue> {
    let file = OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
        .open(path)
        .map_err(|_| invalid("could not open credential reference"))?;
    let metadata = file.metadata()?;
    if !metadata.is_file() || !owned(&metadata, 0o600) {
        return Err(invalid("credential must be an owned 0600 regular file"));
    }
    let bytes = limited(file, 4096)?;
    let text = std::str::from_utf8(&bytes)
        .map_err(|_| invalid("invalid credential header"))?
        .trim_end_matches(['\r', '\n']);
    let token = text
        .strip_prefix("Authorization: Bearer ")
        .filter(|token| !token.is_empty() && token.bytes().all(|b| b.is_ascii_graphic()))
        .ok_or_else(|| invalid("invalid credential header"))?;
    let mut value = header::HeaderValue::from_str(&format!("Bearer {token}"))
        .map_err(|_| invalid("invalid credential header"))?;
    value.set_sensitive(true);
    Ok(value)
}

#[derive(Deserialize)]
pub(crate) struct Mapping {
    schema_version: u32,
    source_id: String,
    gateway_url: String,
    entries: Vec<MappingEntry>,
    #[serde(skip)]
    pub(crate) digest: String,
}

#[derive(Deserialize)]
struct MappingEntry {
    provider: String,
    served: String,
    catalog_provider: Option<String>,
    catalog_model: Option<String>,
    mapping_status: String,
    cache_semantics: String,
    deployment_status: String,
    effective_from: String,
    effective_until: Option<String>,
}

fn utc_ns(value: &str) -> Option<i64> {
    let time = DateTime::parse_from_rfc3339(value).ok()?;
    (time.offset().local_minus_utc() == 0).then_some(())?;
    time.timestamp_nanos_opt()
}

fn now_ns() -> Option<i64> {
    DateTime::<chrono::Utc>::from(SystemTime::now()).timestamp_nanos_opt()
}

impl Mapping {
    fn read(bytes: &[u8]) -> io::Result<Self> {
        let mut mapping: Self =
            serde_json::from_slice(bytes).map_err(|_| invalid("invalid deployment mapping"))?;
        if mapping.schema_version != 1
            || mapping.source_id != SOURCE
            || mapping.gateway_url != ORIGIN
        {
            return Err(invalid("wrong deployment mapping version or origin"));
        }
        if mapping
            .entries
            .iter()
            .any(|entry| entry.interval().is_none())
        {
            return Err(invalid("invalid mapping interval"));
        }
        mapping.digest = format!("{:x}", Sha256::digest(bytes));
        Ok(mapping)
    }

    pub(crate) fn qualified(&self, model: &str, at: i64) -> bool {
        let mut entries = self.entries.iter().filter(|entry| {
            entry.provider == "codex"
                && entry.served == model
                && entry
                    .interval()
                    .is_some_and(|(start, end)| start <= at && at < end)
        });
        let Some(entry) = entries.next() else {
            return false;
        };
        entries.next().is_none()
            && entry.mapping_status == "mapped"
            && entry.deployment_status == "active"
            && entry.cache_semantics == "reported"
            && entry.catalog_provider.as_deref() == Some("openai")
            && entry.catalog_model.as_deref() == Some(model)
    }
}

impl MappingEntry {
    fn interval(&self) -> Option<(i64, i64)> {
        let start = utc_ns(&self.effective_from)?;
        let end = match &self.effective_until {
            Some(value) => utc_ns(value)?,
            None => i64::MAX,
        };
        (start < end).then_some((start, end))
    }
}

#[derive(Deserialize)]
struct Page {
    rows: Vec<WireRow>,
    deleted: Vec<Tombstone>,
    next_cursor: String,
    has_more: bool,
}

#[derive(Deserialize)]
struct Tombstone {
    id: String,
    seq: i64,
}

#[derive(Deserialize)]
struct WireRow {
    id: String,
    seq: i64,
    origin: String,
    t: String,
    #[serde(default)]
    original_ids: OriginalIds,
    #[serde(default)]
    native_session: String,
    #[serde(default)]
    response_id: String,
    provider: String,
    #[serde(default)]
    req: String,
    #[serde(default)]
    served: String,
    #[serde(default)]
    tier_served: String,
    route_id: Option<i64>,
    #[serde(default)]
    tries: u64,
    #[serde(default)]
    handed_on: bool,
    status: u16,
    #[serde(default)]
    rejected: bool,
    #[serde(default)]
    canceled: bool,
    #[serde(default, deserialize_with = "present")]
    err: bool,
    #[serde(default, deserialize_with = "present")]
    err_type: bool,
    #[serde(default)]
    cache_unknown: bool,
    #[serde(rename = "in")]
    input: Option<u64>,
    #[serde(rename = "out")]
    output: Option<u64>,
    cache_read: Option<u64>,
    cache_write: Option<u64>,
    #[serde(default)]
    cache_write_1h: u64,
}

fn present<'de, D: Deserializer<'de>>(de: D) -> Result<bool, D::Error> {
    IgnoredAny::deserialize(de).map(|_| true)
}

#[derive(Default, Deserialize)]
struct OriginalIds {
    native_session_id: Option<String>,
    client_response_id: Option<String>,
}

fn valid_identity(value: &str) -> bool {
    !value.is_empty() && value.len() <= 256 && value.bytes().all(|b| b.is_ascii_graphic())
}

fn valid_row(id: &str, seq: i64) -> bool {
    seq > 0
        && id.strip_prefix("u_").is_some_and(|prefix| {
            prefix.len() == 20 && prefix.bytes().all(|b| b.is_ascii_hexdigit())
        })
}

#[derive(Clone, Copy)]
enum Refusal {
    Invalid,
    Expired,
    Reset,
    FilterChanged,
    Http,
}

impl Refusal {
    fn from_body(body: &[u8]) -> Self {
        #[derive(Deserialize)]
        struct Envelope {
            error: Code,
        }
        #[derive(Deserialize)]
        struct Code {
            code: String,
        }
        match serde_json::from_slice::<Envelope>(body)
            .ok()
            .as_ref()
            .map(|error| error.error.code.as_str())
        {
            Some("cursor_invalid") => Self::Invalid,
            Some("cursor_expired") => Self::Expired,
            Some("cursor_reset") => Self::Reset,
            Some("cursor_filter_changed") => Self::FilterChanged,
            _ => Self::Http,
        }
    }

    fn code(self) -> &'static str {
        match self {
            Self::Invalid => "cursor_invalid",
            Self::Expired => "cursor_expired",
            Self::Reset => "cursor_reset",
            Self::FilterChanged => "cursor_filter_changed",
            Self::Http => "HTTP request refused",
        }
    }
}

enum Reply {
    Page(Page),
    Refused(Refusal),
}

fn database(index: &Path, create: bool) -> io::Result<Option<Connection>> {
    let dir = index.with_file_name("magpie-fixed-route");
    if create {
        match fs::DirBuilder::new().mode(0o700).create(&dir) {
            Ok(()) => {}
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(error),
        }
    }
    let meta = match fs::symlink_metadata(&dir) {
        Ok(meta) => meta,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !meta.is_dir() || !owned(&meta, 0o700) {
        return Err(invalid("evidence directory must be owned and 0700"));
    }
    let path = dir.join("requests.sqlite3");
    if create {
        OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
            .open(&path)?;
    }
    let meta = match fs::symlink_metadata(&path) {
        Ok(meta) => meta,
        Err(error) if !create && error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !meta.is_file() || !owned(&meta, 0o600) {
        return Err(invalid("evidence database must be owned and 0600"));
    }
    let access = if create {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    } else {
        OpenFlags::SQLITE_OPEN_READ_ONLY
    };
    let db = Connection::open_with_flags(path, access | OpenFlags::SQLITE_OPEN_NOFOLLOW)
        .map_err(db_error)?;
    if create {
        db.execute_batch(SCHEMA).map_err(db_error)?;
    }
    Ok(Some(db))
}

fn db_error(_: rusqlite::Error) -> io::Error {
    invalid("evidence database unavailable")
}

fn sync(
    index: &Path,
    activation_time: impl Fn() -> Option<i64>,
    mut request: impl FnMut(&str) -> io::Result<Reply>,
) -> io::Result<()> {
    let mut db = database(index, true)?.expect("created custody database");
    loop {
        let tx = db
            .transaction_with_behavior(TransactionBehavior::Immediate)
            .map_err(db_error)?;
        let saved: Option<(String, i64, Option<String>)> = tx
            .query_row(
                "SELECT cursor,cutoff,refused FROM checkpoint WHERE source=?1",
                [SOURCE],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
            )
            .optional()
            .map_err(db_error)?;
        let cursor = saved.as_ref().map_or("now", |(cursor, _, _)| cursor);
        if let Some((_, _, Some(reason))) = &saved {
            return Err(io::Error::other(format!(
                "Magpie: saved cursor refused ({reason})"
            )));
        }
        let page = match request(cursor)? {
            Reply::Page(page) => page,
            Reply::Refused(reason) => {
                if !matches!(reason, Refusal::Http) && saved.is_some() {
                    tx.execute(
                        "UPDATE checkpoint SET refused=?2 WHERE source=?1",
                        params![SOURCE, reason.code()],
                    )
                    .map_err(db_error)?;
                    tx.commit().map_err(db_error)?;
                }
                return Err(invalid(reason.code()));
            }
        };
        if !page.next_cursor.starts_with("c1.")
            || !valid_identity(&page.next_cursor)
            || (page.next_cursor == cursor
                && (page.has_more || !page.rows.is_empty() || !page.deleted.is_empty()))
            || page.rows.len() + page.deleted.len() > PAGE_ROWS
        {
            return Err(invalid("invalid page checkpoint"));
        }
        if let Some((_, cutoff, _)) = saved {
            apply_page(&tx, cutoff, &page)?;
        } else {
            if page.has_more || !page.rows.is_empty() || !page.deleted.is_empty() {
                return Err(invalid("cursor=now returned historical changes"));
            }
            let cutoff = activation_time().ok_or_else(|| invalid("invalid activation clock"))?;
            tx.execute(
                "INSERT INTO checkpoint VALUES (?1,?2,?3,0,NULL,0)",
                params![SOURCE, cutoff, page.next_cursor],
            )
            .map_err(db_error)?;
        }
        tx.commit().map_err(db_error)?;
        if !page.has_more {
            return Ok(());
        }
    }
}

/// Store only the fields used to qualify fixed Codex calls. Other gateway
/// rows can still make a response pair or route ambiguous.
#[derive(Deserialize, Serialize)]
pub(crate) struct Execution {
    pub(crate) at_ns: i64,
    pub(crate) model: String,
    pub(crate) tier: Tier,
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
}

#[derive(Clone, Copy, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum Tier {
    Default,
    Standard,
    Priority,
}

impl WireRow {
    fn pair(&self) -> Option<(&str, &str)> {
        let session = self.original_ids.native_session_id.as_deref()?;
        let response = self.original_ids.client_response_id.as_deref()?;
        (valid_identity(session) && valid_identity(response)).then_some((session, response))
    }

    fn execution(&self, at_ns: i64, pair: (&str, &str)) -> Option<Execution> {
        let model = fixed_model(&self.req)?;
        if self.provider != "codex"
            || self.served != model
            || pair != (self.native_session.as_str(), self.response_id.as_str())
            || !(200..300).contains(&self.status)
            || self.err
            || self.err_type
            || self.rejected
            || self.canceled
            || self.handed_on
            || self.tries > 1
            || self.cache_unknown
            || self.cache_write? != 0
            || self.cache_write_1h != 0
        {
            return None;
        }
        let tier = match self.tier_served.as_str() {
            "default" => Tier::Default,
            "standard" => Tier::Standard,
            "priority" => Tier::Priority,
            _ => return None,
        };
        Some(Execution {
            at_ns,
            model: model.to_owned(),
            tier,
            input: self.input?,
            output: self.output?,
            cache_read: self.cache_read?,
        })
    }
}

fn apply_page(db: &Connection, cutoff: i64, page: &Page) -> io::Result<()> {
    let mut changes = 0;
    for row in &page.rows {
        if !valid_row(&row.id, row.seq) {
            return Err(invalid("invalid observation identity"));
        }
        let at = utc_ns(&row.t).ok_or_else(|| invalid("invalid execution timestamp"))?;
        let active = row.origin == "gateway" && at >= cutoff;
        let pair = active.then(|| row.pair()).flatten();
        let route = row.route_id.filter(|route| active && *route > 0);
        let execution = pair
            .zip(route)
            .and_then(|(pair, _)| row.execution(at, pair));
        let evidence = execution
            .as_ref()
            .map(serde_json::to_string)
            .transpose()
            .map_err(|_| invalid("invalid execution metadata"))?;
        changes += db
            .execute(
                "INSERT INTO observation VALUES (?1,?2,?3,?4,?5,?6,?7)
             ON CONFLICT(id) DO UPDATE SET seq=excluded.seq,deleted=excluded.deleted,
               native_session=excluded.native_session,response=excluded.response,
               route=excluded.route,evidence=excluded.evidence WHERE excluded.seq>observation.seq",
                params![
                    row.id,
                    row.seq,
                    !active,
                    pair.map(|pair| pair.0),
                    pair.map(|pair| pair.1),
                    route,
                    evidence
                ],
            )
            .map_err(db_error)?;
    }
    for row in &page.deleted {
        if !valid_row(&row.id, row.seq) {
            return Err(invalid("invalid deletion identity"));
        }
        changes += db
            .execute(
                "INSERT INTO observation VALUES (?1,?2,1,NULL,NULL,NULL,NULL)
             ON CONFLICT(id) DO UPDATE SET seq=excluded.seq,deleted=1,native_session=NULL,
               response=NULL,route=NULL,evidence=NULL WHERE excluded.seq>observation.seq",
                params![row.id, row.seq],
            )
            .map_err(db_error)?;
    }
    db.execute(
        "UPDATE checkpoint SET cursor=?2,revision=revision+?3,has_more=?4 WHERE source=?1",
        params![
            SOURCE,
            page.next_cursor,
            i64::from(changes > 0),
            page.has_more
        ],
    )
    .map_err(db_error)?;
    Ok(())
}

pub(crate) struct Evidence {
    db: Connection,
    pub(crate) cutoff_ns: i64,
    pub(crate) revision: i64,
}

impl Evidence {
    fn open(index: &Path) -> io::Result<Self> {
        let db = database(index, false)?.ok_or_else(|| invalid("missing feed database"))?;
        Self::snapshot(db)
    }

    fn snapshot(db: Connection) -> io::Result<Self> {
        db.execute_batch("BEGIN DEFERRED").map_err(db_error)?;
        let (cutoff_ns, revision, refused, has_more) = db
            .query_row(
                "SELECT cutoff,revision,refused,has_more FROM checkpoint WHERE source=?1",
                [SOURCE],
                |row| {
                    Ok((
                        row.get(0)?,
                        row.get(1)?,
                        row.get::<_, Option<String>>(2)?,
                        row.get::<_, bool>(3)?,
                    ))
                },
            )
            .map_err(db_error)?;
        if refused.is_some() || has_more {
            return Err(invalid(
                "feed drain incomplete; rerun or check the saved cursor",
            ));
        }
        Ok(Self {
            db,
            cutoff_ns,
            revision,
        })
    }

    pub(crate) fn lookup(&self, session: &str, response: &str) -> io::Result<Option<Execution>> {
        let evidence: Option<String> = self
            .db
            .prepare_cached(
                "SELECT o.evidence FROM observation o
             WHERE NOT o.deleted AND o.evidence IS NOT NULL
               AND o.native_session=?1 AND o.response=?2
               AND NOT EXISTS (
                 SELECT 1 FROM observation p WHERE NOT p.deleted AND p.id<>o.id
                   AND p.native_session=o.native_session AND p.response=o.response
               )
               AND NOT EXISTS (
                 SELECT 1 FROM observation r WHERE NOT r.deleted AND r.id<>o.id AND r.route=o.route
               )",
            )
            .map_err(db_error)?
            .query_row(params![session, response], |row| row.get(0))
            .optional()
            .map_err(db_error)?;
        evidence
            .map(|body| {
                serde_json::from_str(&body).map_err(|_| invalid("invalid retained execution"))
            })
            .transpose()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::{Value, json};

    const ORIGINAL: &str = "u_00000000000000000001";
    const OTHER: &str = "u_00000000000000000002";
    const MODEL: &str = "gpt-6.2-sol";

    fn row(id: &str, seq: i64, route: i64) -> Value {
        json!({
            "id": id, "seq": seq, "origin": "gateway", "t": "2026-12-01T01:55:00Z",
            "original_ids": {"native_session_id":"session","client_response_id":"response"},
            "native_session":"session", "response_id":"response", "provider":"codex",
            "req":"onsager/codex/gpt-6.2-sol", "served":MODEL, "tier_served":"default",
            "route_id":route, "status":200, "in":7, "out":2, "cache_read":1, "cache_write":0,
            "callerKeyName":"private-label", "providerAccount":"user@example.invalid", "cost":42
        })
    }

    fn page(rows: Vec<Value>, deleted: Vec<Value>, has_more: bool) -> Page {
        serde_json::from_value(json!({
            "rows":rows,"deleted":deleted,"next_cursor":"c1.fixture","has_more":has_more
        }))
        .unwrap()
    }

    #[test]
    fn complete_snapshot_resolves_collisions_and_removes_withdrawn_evidence() {
        let db = Connection::open_in_memory().unwrap();
        db.execute_batch(SCHEMA).unwrap();
        db.execute(
            "INSERT INTO checkpoint VALUES (?1,0,'c1.initial',0,NULL,0)",
            [SOURCE],
        )
        .unwrap();
        apply_page(&db, 0, &page(vec![row(ORIGINAL, 1, 19)], vec![], false)).unwrap();
        apply_page(&db, 0, &page(vec![row(OTHER, 2, 20)], vec![], true)).unwrap();
        let now_partial: bool = db
            .query_row("SELECT has_more FROM checkpoint", [], |r| r.get(0))
            .unwrap();
        assert!(now_partial);

        apply_page(
            &db,
            0,
            &page(vec![], vec![json!({"id":OTHER,"seq":3})], false),
        )
        .unwrap();
        let evidence = Evidence::snapshot(db).unwrap();
        let found = evidence.lookup("session", "response").unwrap().unwrap();
        assert_eq!(found.model, MODEL);
        let retained: String = evidence
            .db
            .query_row(
                "SELECT evidence FROM observation WHERE id=?1",
                [ORIGINAL],
                |row| row.get(0),
            )
            .unwrap();
        assert!(!retained.contains("private-label"));
        assert!(!retained.contains("example.invalid"));
        assert!(!retained.contains("cost"));
        let db = evidence.db;
        db.execute_batch("COMMIT").unwrap();

        let mut other = row(OTHER, 4, 19);
        other["response_id"] = json!("unrelated-response");
        other["original_ids"]["client_response_id"] = json!("unrelated-response");
        apply_page(&db, 0, &page(vec![other], vec![], false)).unwrap();
        let evidence = Evidence::snapshot(db).unwrap();
        assert!(evidence.lookup("session", "response").unwrap().is_none());
        let db = evidence.db;
        db.execute_batch("COMMIT").unwrap();

        apply_page(
            &db,
            0,
            &page(
                vec![],
                vec![json!({"id":ORIGINAL,"seq":5}), json!({"id":OTHER,"seq":6})],
                false,
            ),
        )
        .unwrap();
        apply_page(&db, 0, &page(vec![row(ORIGINAL, 1, 19)], vec![], false)).unwrap();
        assert!(
            Evidence::snapshot(db)
                .unwrap()
                .lookup("session", "response")
                .unwrap()
                .is_none()
        );
    }

    #[test]
    fn only_exact_successful_fixed_executions_supply_evidence() {
        let valid = row(ORIGINAL, 1, 10);
        for (field, replacement) in [
            ("req", json!("group/auto-claude-opus-5-5")),
            ("serveD", json!("ignored unknown field")),
            ("served", json!("gpt-6.2-astra")),
            ("provider", json!("openrouter")),
            ("tier_served", json!("")),
            ("status", json!(499)),
            ("tries", json!(2)),
            ("handed_on", json!(true)),
            ("cache_unknown", json!(true)),
            ("cache_write", json!(1)),
            ("cache_read", Value::Null),
            ("response_id", json!("different")),
            ("err", json!("upstream failure")),
        ] {
            let mut wire = valid.clone();
            wire[field] = replacement;
            let wire: WireRow = serde_json::from_value(wire).unwrap();
            assert_eq!(
                wire.execution(0, wire.pair().unwrap()).is_some(),
                field == "serveD",
                "{field}"
            );
        }
    }
}
