//! Origin-local custody for the authorized Magpie request feed.
use std::{
    collections::BTreeMap,
    fs::{self, File, OpenOptions},
    io::{self, Read},
    os::unix::fs::{DirBuilderExt, MetadataExt, OpenOptionsExt},
    path::{Path, PathBuf},
    time::{Duration, SystemTime},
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
const SCHEMA: &str = "
CREATE TABLE IF NOT EXISTS checkpoint (
  source TEXT PRIMARY KEY, cutoff INTEGER NOT NULL, cursor TEXT NOT NULL,
  revision INTEGER NOT NULL, refused TEXT, has_more INTEGER NOT NULL
) STRICT;
CREATE TABLE IF NOT EXISTS observation (
  id TEXT PRIMARY KEY, seq INTEGER NOT NULL, deleted INTEGER NOT NULL,
  native_session TEXT NOT NULL, response TEXT NOT NULL, route INTEGER NOT NULL,
  evidence TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS response_pair ON observation(native_session,response,deleted);
CREATE INDEX IF NOT EXISTS active_route ON observation(route) WHERE NOT deleted;
CREATE TABLE IF NOT EXISTS withdrawal (
  ordinal INTEGER PRIMARY KEY, id TEXT NOT NULL
) STRICT;
CREATE INDEX IF NOT EXISTS withdrawal_by_id ON withdrawal(id,ordinal);
CREATE VIEW IF NOT EXISTS qualified_observation AS
  SELECT o.* FROM observation o
  WHERE NOT o.deleted AND o.evidence <> 'null'
    AND NOT EXISTS (SELECT 1 FROM observation p WHERE NOT p.deleted AND p.id<>o.id
                    AND p.native_session=o.native_session AND p.response=o.response)
    AND NOT EXISTS (SELECT 1 FROM observation r WHERE NOT r.deleted AND r.id<>o.id
                    AND r.route=o.route);
-- Capture priced candidates before they lose qualification. Existing IDs
-- reach the update trigger only if the upsert accepts their revision.
CREATE TRIGGER IF NOT EXISTS withdraw_insert BEFORE INSERT ON observation
WHEN NOT new.deleted AND NOT EXISTS (SELECT 1 FROM observation WHERE id=new.id)
BEGIN
  INSERT INTO withdrawal(id)
    SELECT id FROM qualified_observation WHERE route=new.route
    UNION
    SELECT id FROM qualified_observation
      WHERE native_session=new.native_session AND response=new.response;
END;
CREATE TRIGGER IF NOT EXISTS withdraw_update BEFORE UPDATE ON observation
WHEN new.deleted OR old.deleted OR new.route<>old.route OR new.evidence<>old.evidence
BEGIN
  INSERT INTO withdrawal(id) SELECT id FROM qualified_observation WHERE id=old.id
    UNION
    SELECT id FROM qualified_observation WHERE NOT new.deleted AND id<>old.id AND route=new.route
    UNION
    SELECT id FROM qualified_observation WHERE NOT new.deleted AND id<>old.id
      AND native_session=new.native_session AND response=new.response;
END;
";

/// Operator-supplied references. The credential is read only by the feed client.
#[derive(Clone, Debug)]
pub struct MagpieFeed {
    pub map: PathBuf,
    pub credential_file: PathBuf,
}

impl MagpieFeed {
    pub fn sync(&self, index: &Path, cancelled: impl Fn() -> bool) -> io::Result<()> {
        let mapping = Mapping::read(&limited(File::open(&self.map)?, 1024 * 1024)?)?;
        let credential = authorization(&self.credential_file)?;
        let client = Client::builder()
            .redirect(reqwest::redirect::Policy::none())
            .no_proxy()
            .connect_timeout(Duration::from_secs(10))
            .timeout(Duration::from_secs(30))
            .build()
            .map_err(|_| invalid("could not configure the HTTPS client"))?;
        sync(index, &mapping, cancelled, now_ns, |cursor| {
            let response = client
                .get(format!("{ORIGIN}{REQUESTS}"))
                .query(&[("cursor", cursor), ("via", "through"), ("limit", "100")])
                .header(header::AUTHORIZATION, credential.clone())
                .send()
                .map_err(|_| invalid("request failed"))?;
            let status = response.status();
            let body = limited(response, 4 * 1024 * 1024)?;
            if !status.is_success() {
                return Ok(Reply::Refused(Refusal::from_body(&body)));
            }
            let page = serde_json::from_slice(&body).map_err(|_| invalid("invalid feed page"))?;
            Ok(Reply::Page(page))
        })
    }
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
struct Mapping {
    schema_version: u32,
    source_id: String,
    gateway_url: String,
    entries: Vec<MappingEntry>,
    #[serde(skip)]
    digest: String,
}

#[derive(Deserialize)]
struct MappingEntry {
    provider: String,
    served: String,
    catalog_provider: Option<String>,
    catalog_model: Option<String>,
    mapping_status: String,
    billing_mode: String,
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

    fn catalog(&self, provider: &str, served: &str, at: i64) -> Option<Catalog> {
        let mut entries = self.entries.iter().filter(|entry| {
            entry.provider == provider
                && entry.served == served
                && entry
                    .interval()
                    .is_some_and(|(start, end)| start <= at && at < end)
        });
        let entry = entries.next()?;
        if entries.next().is_some()
            || entry.mapping_status != "mapped"
            || entry.deployment_status != "active"
            || entry.cache_semantics != "reported"
            || !matches!(
                entry.billing_mode.as_str(),
                "api_payg" | "api_prepaid" | "subscription" | "subscription_credits"
            )
        {
            return None;
        }
        Some(Catalog {
            provider: entry.catalog_provider.clone()?,
            model: entry.catalog_model.clone()?,
            billing_mode: entry.billing_mode.clone(),
            mapping: self.digest.clone(),
        })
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

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Catalog {
    pub(crate) provider: String,
    pub(crate) model: String,
    billing_mode: String,
    pub(crate) mapping: String,
}

#[derive(Debug, Deserialize, Serialize)]
pub(crate) struct Execution {
    pub(crate) at_ns: i64,
    backend: String,
    served: String,
    pub(crate) tier: String,
    pub(crate) catalog: Catalog,
    pub(crate) input: u64,
    pub(crate) output: u64,
    pub(crate) cache_read: u64,
    pub(crate) cache_write_5m: u64,
    pub(crate) cache_write_1h: u64,
}

impl WireRow {
    fn pair(&self) -> Option<(&str, &str)> {
        if self.origin != "gateway" || self.handed_on {
            return None;
        }
        let session = self.original_ids.native_session_id.as_deref()?;
        let response = self.original_ids.client_response_id.as_deref()?;
        (session == self.native_session
            && response == self.response_id
            && valid_identity(session)
            && valid_identity(response))
        .then_some((session, response))
    }

    fn execution(&self, mapping: &Mapping, at: i64) -> Option<Execution> {
        if !(200..300).contains(&self.status)
            || self.err
            || self.err_type
            || self.rejected
            || self.canceled
            || self.tries > 1
            || self.route_id.is_none_or(|id| id <= 0)
            || self.cache_unknown
            || self.served.is_empty()
            || self.tier_served.is_empty()
        {
            return None;
        }
        Some(Execution {
            at_ns: at,
            backend: self.provider.clone(),
            served: self.served.clone(),
            tier: self.tier_served.clone(),
            catalog: mapping.catalog(&self.provider, &self.served, at)?,
            input: self.input?,
            output: self.output?,
            cache_read: self.cache_read?,
            cache_write_5m: self.cache_write?.checked_sub(self.cache_write_1h)?,
            cache_write_1h: self.cache_write_1h,
        })
    }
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
    let dir = index.with_file_name("magpie-execution");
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
    mapping: &Mapping,
    cancelled: impl Fn() -> bool,
    activation_time: impl Fn() -> Option<i64>,
    mut request: impl FnMut(&str) -> io::Result<Reply>,
) -> io::Result<()> {
    let mut db = database(index, true)?.expect("created custody database");
    loop {
        if cancelled() {
            return Err(io::Error::new(
                io::ErrorKind::Interrupted,
                "Magpie polling cancelled",
            ));
        }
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
            || (page.has_more && page.next_cursor == cursor)
            || page.rows.len() + page.deleted.len() > PAGE_ROWS
        {
            return Err(invalid("invalid page checkpoint"));
        }
        if let Some((_, cutoff, _)) = saved {
            apply_page(&tx, cutoff, mapping, &page)?;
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

fn apply_page(db: &Connection, cutoff: i64, mapping: &Mapping, page: &Page) -> io::Result<()> {
    let mut changes = 0;
    for row in &page.rows {
        if !valid_row(&row.id, row.seq) {
            return Err(invalid("invalid observation identity"));
        }
        let at = utc_ns(&row.t).ok_or_else(|| invalid("invalid execution timestamp"))?;
        let Some((session, response)) = row.pair().filter(|_| at >= cutoff) else {
            changes += db.execute(
                "UPDATE observation SET seq=?2,deleted=1,evidence='null' WHERE id=?1 AND seq<?2",
                params![row.id, row.seq],
            ).map_err(db_error)?;
            continue;
        };
        let evidence = serde_json::to_string(&row.execution(mapping, at))
            .map_err(|_| invalid("invalid execution metadata"))?;
        changes += db.execute(
            "INSERT INTO observation VALUES (?1,?2,0,?3,?4,?5,?6)
             ON CONFLICT(id) DO UPDATE SET seq=excluded.seq,
               deleted=NOT (observation.native_session=''
                            OR (observation.native_session=excluded.native_session
                                AND observation.response=excluded.response)),
               native_session=coalesce(nullif(observation.native_session,''),excluded.native_session),
               response=coalesce(nullif(observation.response,''),excluded.response),
               route=excluded.route,evidence=excluded.evidence
             WHERE excluded.seq > observation.seq",
            params![row.id, row.seq, session, response, row.route_id.unwrap_or_default(), evidence],
        ).map_err(db_error)?;
    }
    for gone in &page.deleted {
        if !valid_row(&gone.id, gone.seq) {
            return Err(invalid("invalid deletion identity"));
        }
        changes += db
            .execute(
                "INSERT INTO observation VALUES (?1,?2,1,'','',0,'null')
             ON CONFLICT(id) DO UPDATE SET seq=excluded.seq,deleted=1,evidence='null'
             WHERE excluded.seq > observation.seq",
                params![gone.id, gone.seq],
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
    pub(crate) cutoff_ms: i64,
    pub(crate) revision: String,
}

pub(crate) enum Match {
    Unseen,
    Unqualified,
    Executed(Box<Execution>, semon_asi::input::PriceEvidence),
}

impl Evidence {
    pub(crate) fn open(index: &Path) -> io::Result<Option<Self>> {
        let Some(db) = database(index, false)? else {
            return Ok(None);
        };
        db.execute_batch("BEGIN DEFERRED").map_err(db_error)?;
        let saved: Option<(i64, i64, Option<String>, bool)> = db
            .query_row(
                "SELECT cutoff,revision,refused,has_more FROM checkpoint WHERE source=?1",
                [SOURCE],
                |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
            )
            .optional()
            .map_err(db_error)?;
        let Some((cutoff, revision, refused, has_more)) = saved else {
            return Ok(None);
        };
        if let Some(reason) = refused {
            return Err(io::Error::other(format!(
                "Magpie: saved cursor refused ({reason})"
            )));
        }
        if has_more {
            return Err(invalid(
                "resume the incomplete feed drain before materializing",
            ));
        }
        // Exclude the partially elapsed millisecond at activation.
        let cutoff_ms = cutoff.div_euclid(1_000_000) + i64::from(cutoff.rem_euclid(1_000_000) != 0);
        Ok(Some(Self {
            db,
            cutoff_ms,
            revision: format!("{cutoff}/{revision}"),
        }))
    }

    pub(crate) fn withdrawals(
        &self,
        after: i64,
        limit: i64,
    ) -> rusqlite::Result<(i64, BTreeMap<String, i64>)> {
        let mut stmt = self.db.prepare_cached(
            "SELECT ordinal,id FROM withdrawal WHERE ordinal>?1 ORDER BY ordinal LIMIT ?2",
        )?;
        let mut rows = stmt.query(params![after, limit])?;
        let mut through = after;
        let mut withdrawn = BTreeMap::new();
        while let Some(row) = rows.next()? {
            through = row.get(0)?;
            withdrawn.insert(price_evidence_id(&row.get::<_, String>(1)?), through);
        }
        Ok((through, withdrawn))
    }

    pub(crate) fn lookup(&self, session: &str, response: &str) -> rusqlite::Result<Match> {
        let matched = self
            .db
            .prepare_cached(
                "SELECT o.id, q.evidence,
                        (SELECT coalesce(max(w.ordinal),0) FROM withdrawal w WHERE w.id=q.id)
                 FROM observation o
                 LEFT JOIN qualified_observation q ON q.id=o.id
                 WHERE o.native_session=?1 AND o.response=?2 ORDER BY o.deleted LIMIT 1",
            )?
            .query_row(params![session, response], |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, Option<String>>(1)?,
                    row.get(2)?,
                ))
            })
            .optional()?;
        let Some((id, evidence, withdrawal_ordinal)) = matched else {
            return Ok(Match::Unseen);
        };
        let Some(evidence) = evidence else {
            return Ok(Match::Unqualified);
        };
        let execution =
            serde_json::from_str(&evidence).map_err(|_| rusqlite::Error::InvalidQuery)?;
        let binding = semon_asi::input::PriceEvidence {
            id: price_evidence_id(&id),
            withdrawal_ordinal,
        };
        Ok(Match::Executed(Box::new(execution), binding))
    }
}

fn price_evidence_id(id: &str) -> String {
    format!("{:x}", Sha256::digest(format!("{SOURCE}/{id}")))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use serde_json::{Value, json};

    pub(crate) const CUTOVER: &str = "2026-11-24T00:00:30Z";
    pub(crate) const EXECUTED: &str = "2026-11-24T00:00:55.123456789Z";

    fn mapping() -> Mapping {
        let entry = |provider, served, catalog_provider, catalog_model, billing, cache| {
            json!({
                "provider": provider, "served": served, "catalog_provider": catalog_provider,
                "catalog_model": catalog_model, "mapping_status": "mapped", "billing_mode": billing,
                "cache_semantics": cache, "deployment_status": "active",
                "effective_from": CUTOVER, "effective_until": "2026-11-25T00:00:00Z"
            })
        };
        Mapping::read(
            &serde_json::to_vec(&json!({
                "schema_version": 1, "source_id": SOURCE, "gateway_url": ORIGIN,
                "entries": [
                    entry("wokey", "claude-opus-5-5", "anthropic", "claude-opus-5-5", "api_payg", "reported"),
                    entry("codex", "gpt-6.1-sol", "openai", "gpt-6.1-sol", "subscription", "reported"),
                    entry("kiro", "claude-opus-5.5", "anthropic", "claude-opus-5-5", "subscription_credits", "unknown"),
                ]
            }))
            .unwrap(),
        )
        .unwrap()
    }

    pub(crate) fn fixture_row(seq: i64, session: &str, response: &str) -> Value {
        json!({
            "id": format!("u_{seq:020x}"), "seq": seq, "route_id": seq, "t": EXECUTED,
            "origin": "gateway", "provider": "wokey", "model": "configured-only",
            "native_session": session, "response_id": response, "status": 200,
            "original_ids": {"native_session_id": session, "client_response_id": response},
            "req": "claude-sonnet-4-5", "served": "claude-opus-5-5", "tier_served": "standard",
            "in": 10, "out": 5, "cache_read": 0, "cache_write": 0,
            "cost": 987654.321, "providerAccount": "SYNTHETIC-ACCOUNT", "callerKeyId": "SYNTHETIC-KEY",
        })
    }

    pub(crate) fn fixture_sync(
        index: &Path,
        cursor: &str,
        next: &str,
        rows: Vec<Value>,
        deleted: Vec<Value>,
    ) {
        let page =
            json!({"rows": rows, "deleted": deleted, "next_cursor": next, "has_more": false});
        sync(
            index,
            &mapping(),
            || false,
            || utc_ns(CUTOVER),
            |actual| {
                assert_eq!(actual, cursor);
                Ok(Reply::Page(serde_json::from_value(page.clone()).unwrap()))
            },
        )
        .unwrap();
    }

    #[test]
    fn exact_mapping_intervals_and_ambiguity() {
        let mut map = mapping();
        assert!(
            map.catalog("wokey", "claude-opus-5-5", utc_ns(CUTOVER).unwrap())
                .is_some()
        );
        assert!(
            map.catalog("wokey", "claude-opus-5-5", utc_ns(CUTOVER).unwrap() - 1)
                .is_none()
        );
        assert!(
            map.catalog(
                "wokey",
                "claude-opus-5-5",
                utc_ns("2026-11-25T00:00:00Z").unwrap()
            )
            .is_none()
        );
        assert!(
            map.catalog("kiro", "claude-opus-5.5", utc_ns(EXECUTED).unwrap())
                .is_none()
        );
        assert!(
            map.catalog("wokey", "claude-opus-5.5", utc_ns(EXECUTED).unwrap())
                .is_none()
        );
        map.entries.push(mapping().entries.remove(0));
        assert!(
            map.catalog("wokey", "claude-opus-5-5", utc_ns(EXECUTED).unwrap())
                .is_none()
        );
    }

    pub(crate) fn fixture_refusal(index: &Path, cursor: &str) {
        let error = sync(
            index,
            &mapping(),
            || false,
            now_ns,
            |actual| {
                assert_eq!(actual, cursor);
                Ok(Reply::Refused(Refusal::from_body(
                    br#"{"error":{"code":"cursor_expired","message":"SYNTHETIC-PRIVATE"}}"#,
                )))
            },
        )
        .unwrap_err();
        assert_eq!(error.to_string(), "Magpie: cursor_expired");
        let refused = Evidence::open(index).err().expect("refused checkpoint");
        assert_eq!(
            refused.to_string(),
            "Magpie: saved cursor refused (cursor_expired)"
        );
    }
}
