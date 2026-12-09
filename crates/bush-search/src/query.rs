use std::{collections::BTreeMap, io};

use rusqlite::{Connection, Transaction, TransactionBehavior, params};
use serde::{Deserialize, Serialize};

use crate::{
    Result,
    schema::Corpus,
    text::{redact_metadata, truncate},
};

mod tokenizer;

const HOUR_MS: i64 = 3_600_000;
const RETENTION_MS: i64 = 14 * 24 * HOUR_MS;
const MAX_EXPRESSION_BYTES: usize = 8192;

#[derive(Clone, Copy, Debug, Default, Deserialize, Serialize, PartialEq, Eq)]
#[serde(rename_all = "snake_case")]
pub enum SearchScope {
    #[default]
    Fleet,
    FleetAndOwnerLog,
}

impl SearchScope {
    fn as_str(self) -> &'static str {
        match self {
            Self::Fleet => "fleet",
            Self::FleetAndOwnerLog => "fleet_and_owner_log",
        }
    }

    fn cursor_predicate(self) -> &'static str {
        match self {
            Self::Fleet => "scope='fleet'",
            Self::FleetAndOwnerLog => "scope IN ('fleet', 'owner_log')",
        }
    }
}

#[derive(Default)]
pub struct SearchRequest<'a> {
    pub query: &'a str,
    pub scope: SearchScope,
    pub kind: Option<&'a str>,
    pub host: Option<&'a str>,
    pub thread: Option<&'a str>,
    pub repo: Option<&'a str>,
    pub since: Option<i64>,
    pub limit: Option<u8>,
}

#[derive(Debug, Clone, Default)]
pub struct MemoryPolicyExpectation {
    pub configured: bool,
    pub fleet_revision: Option<String>,
    pub owner_revision: Option<String>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct Hit {
    pub id: i64,
    pub kind: String,
    pub host: String,
    pub thread: Option<String>,
    pub repo: Option<String>,
    pub path_or_link: String,
    pub authored_at_ms: Option<i64>,
    pub snippet: String,
    pub score: f64,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct SearchResponse {
    pub total: i64,
    pub hits: Vec<Hit>,
    pub index_as_of: BTreeMap<String, Option<i64>>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct SourceStatus {
    pub source_id: String,
    pub source_kind: String,
    pub scope: String,
    pub received_cursor: Option<String>,
    pub received_at_ms: Option<i64>,
    pub indexed_cursor: Option<String>,
    pub indexed_at_ms: Option<i64>,
    pub state: String,
    pub lag_secs: Option<i64>,
}

#[derive(Debug, PartialEq, Serialize)]
pub struct StatusResponse {
    pub hosts: BTreeMap<String, HostStatus>,
    pub zero_results: i64,
}

#[derive(Debug, Default, PartialEq, Serialize)]
pub struct HostStatus {
    pub sources: Vec<SourceStatus>,
    pub index_as_of: Option<i64>,
    pub lag_secs: Option<i64>,
}

fn invalid(message: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

pub fn compile_query(conn: &Connection, query: &str) -> Result<String> {
    if query.chars().take(513).count() > 512 {
        return Err(invalid("search query exceeds 512 characters").into());
    }
    let tokenizer = tokenizer::Tokenizer::new(conn)?;
    let terms = tokenizer.terms(query)?;
    if terms.is_empty() {
        return Err(invalid("search query contains no terms").into());
    }

    // This table is reserved for fleet glossary aliases.
    let mut stmt =
        conn.prepare("SELECT alias, target FROM glossary_aliases ORDER BY alias, target")?;
    let rows = stmt.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })?;
    let mut aliases = BTreeMap::<Vec<String>, Vec<String>>::new();
    for row in rows {
        let (alias, target) = row?;
        if alias.chars().take(513).count() > 512 || target.chars().take(513).count() > 512 {
            continue;
        }
        let phrase = tokenizer.terms(&alias)?;
        if phrase.is_empty()
            || !terms
                .windows(phrase.len())
                .any(|part| part == phrase.as_slice())
        {
            continue;
        }
        let target = tokenizer.terms(&target)?;
        if !target.is_empty() {
            let group = aliases.entry(phrase).or_default();
            let target = prefix(&target);
            if !group.contains(&target) {
                if group.len() == 32 {
                    return Err(invalid("search alias has too many expansions").into());
                }
                group.push(target);
            }
        }
    }

    let mut compiled = Vec::new();
    let mut at = 0;
    while at < terms.len() {
        let tail = &terms[at..];
        let alias = (1..=tail.len())
            .rev()
            .find_map(|len| aliases.get(&tail[..len]).map(|targets| (len, targets)));
        if let Some((len, targets)) = alias {
            let mut group = format!("({}", prefix(&tail[..len]));
            for target in targets {
                if group.len() + target.len() + 5 > MAX_EXPRESSION_BYTES {
                    return Err(invalid("expanded search query is too long").into());
                }
                group.push_str(" OR ");
                group.push_str(target);
            }
            group.push(')');
            compiled.push(group);
            at += len;
        } else {
            compiled.push(prefix(&tail[..1]));
            at += 1;
        }
    }
    let expression = compiled.join(" AND ");
    if expression.len() > MAX_EXPRESSION_BYTES {
        return Err(invalid("expanded search query is too long").into());
    }
    Ok(expression)
}

fn prefix(phrase: &[String]) -> String {
    format!("\"{}\"*", phrase.join(" ").replace('"', "\"\""))
}

fn branch(corpus: Corpus, columns: &str) -> String {
    branch_fts(corpus, corpus.fts(), columns)
}

fn branch_fts(corpus: Corpus, fts: &str, columns: &str) -> String {
    let scope = corpus.as_str();
    format!(
        "SELECT {columns} FROM {fts} JOIN documents d ON d.id={fts}.rowid
         WHERE {fts} MATCH ?1 AND d.scope='{scope}'
           AND (?2 IS NULL OR d.kind=?2)
           AND (?3 IS NULL OR d.host=?3)
           AND (?4 IS NULL OR d.thread=?4)
           AND (?5 IS NULL OR d.repo=?5)
           AND (?6 IS NULL OR d.authored_at_ms>=?6)
           AND (d.kind!='memory' OR EXISTS (SELECT 1 FROM source_cursors sc WHERE sc.source_id=d.source_id AND sc.scope=d.scope AND sc.source_kind='memory' AND sc.state='ready'))"
    )
}

fn hit_branch(corpus: Corpus) -> String {
    let fts = corpus.fts();
    branch(
        corpus,
        &format!(
            "d.id, d.kind, d.host, d.thread, d.repo, d.path_or_link, d.authored_at_ms,
         bm25({fts}) AS score, snippet({fts}, 0, '', '', '…', 24) AS excerpt, d.source_key"
        ),
    )
}

fn memory_branch(columns: &str) -> String {
    branch_fts(Corpus::Fleet, "documents_fleet_memory_fts", columns)
}

fn with_scope(scope: SearchScope, select: impl Fn(Corpus) -> String) -> String {
    let fleet = select(Corpus::Fleet);
    match scope {
        SearchScope::Fleet => fleet,
        SearchScope::FleetAndOwnerLog => format!("{fleet} UNION ALL {}", select(Corpus::OwnerLog)),
    }
}

pub fn search(conn: &Connection, request: &SearchRequest<'_>) -> Result<SearchResponse> {
    search_with_owner_check(conn, request, |_| Ok(()))
}

pub fn search_with_owner_check<F>(
    conn: &Connection,
    request: &SearchRequest<'_>,
    check_owner: F,
) -> Result<SearchResponse>
where
    F: FnOnce(&Connection) -> Result<()>,
{
    search_with_checks(
        conn,
        request,
        &MemoryPolicyExpectation::default(),
        check_owner,
    )
}

pub fn search_with_checks<F>(
    conn: &Connection,
    request: &SearchRequest<'_>,
    expectation: &MemoryPolicyExpectation,
    check_owner: F,
) -> Result<SearchResponse>
where
    F: FnOnce(&Connection) -> Result<()>,
{
    let limit = request.limit.unwrap_or(10);
    if !(1..=50).contains(&limit) {
        return Err(invalid("search limit must be between 1 and 50").into());
    }
    // Validate and compile before the owner freshness check so invalid input
    // retains its client-error classification.
    let expression = compile_query(conn, request.query)?;
    let tx = conn.unchecked_transaction()?;
    let policy_in_db: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM source_cursors WHERE source_kind='memory_policy')",
        [],
        |r| r.get(0),
    )?;
    let required = expectation.configured || policy_in_db;
    let mut fleet_memory_ready = !required;
    let mut owner_memory_ready = !required;
    if required {
        let fleet_ok = policy_scope_ready(&tx, "fleet", expectation.fleet_revision.as_deref())?;
        let owner_ok = if request.scope == SearchScope::FleetAndOwnerLog {
            policy_scope_ready(&tx, "owner_log", expectation.owner_revision.as_deref())?
        } else {
            true
        };
        fleet_memory_ready = fleet_ok;
        owner_memory_ready = owner_ok;
        if request.scope == SearchScope::FleetAndOwnerLog && !owner_ok {
            return Err(io::Error::other("memory policy is unverified or unreconciled").into());
        }
        if request.kind == Some("memory") && !fleet_ok {
            return Err(io::Error::other("memory policy is unverified or unreconciled").into());
        }
    }
    if request.scope == SearchScope::FleetAndOwnerLog {
        check_owner(&tx)?;
        let unavailable: bool = tx.query_row(
            "SELECT NOT EXISTS (
                 SELECT 1 FROM source_cursors WHERE scope='owner_log' AND state='ready' AND source_kind!='memory_policy'
             ) OR EXISTS (
                 SELECT 1 FROM source_cursors WHERE scope='owner_log' AND state!='ready'
             )",
            [],
            |row| row.get(0),
        )?;
        if unavailable {
            return Err(io::Error::new(
                io::ErrorKind::NotConnected,
                "owner-log source is unavailable",
            )
            .into());
        }
    }
    let count = with_scope(request.scope, |corpus| {
        let mut sql = branch(corpus, "count(*) AS n");
        if (corpus == Corpus::Fleet && !fleet_memory_ready)
            || (corpus == Corpus::OwnerLog && !owner_memory_ready)
        {
            sql.push_str(" AND d.kind!='memory'");
        }
        sql
    });
    let count = if fleet_memory_ready {
        format!("{count} UNION ALL {}", memory_branch("count(*) AS n"))
    } else {
        count
    };
    let total = tx.query_row(
        &format!("SELECT sum(n) FROM ({count})"),
        params![
            expression,
            request.kind,
            request.host,
            request.thread,
            request.repo,
            request.since
        ],
        |row| row.get(0),
    )?;
    let hits = {
        let matches = with_scope(request.scope, |corpus| {
            let mut sql = hit_branch(corpus);
            if corpus == Corpus::Fleet && !fleet_memory_ready
                || corpus == Corpus::OwnerLog && !owner_memory_ready
            {
                sql.push_str(" AND d.kind!='memory'");
            }
            sql
        });
        let matches = if fleet_memory_ready {
            format!("{matches} UNION ALL {}", hit_branch_memory())
        } else {
            matches
        };
        let mut stmt = tx.prepare(&format!(
            "{matches} ORDER BY score ASC, authored_at_ms DESC NULLS LAST, source_key ASC LIMIT ?7"
        ))?;
        stmt.query_map(
            params![
                expression,
                request.kind,
                request.host,
                request.thread,
                request.repo,
                request.since,
                limit
            ],
            |row| {
                let excerpt: String = row.get(8)?;
                Ok(Hit {
                    id: row.get(0)?,
                    kind: row.get(1)?,
                    host: row.get(2)?,
                    thread: row.get(3)?,
                    repo: row.get(4)?,
                    path_or_link: row.get(5)?,
                    authored_at_ms: row.get(6)?,
                    score: row.get(7)?,
                    snippet: truncate(&excerpt, 200),
                })
            },
        )?
        .collect::<rusqlite::Result<Vec<_>>>()?
    };
    let index_as_of = {
        let memory_cursor_filter = match request.scope {
            SearchScope::Fleet => {
                format!("AND (source_kind!='memory' OR (scope='fleet' AND {fleet_memory_ready}))")
            }
            SearchScope::FleetAndOwnerLog => format!(
                "AND (source_kind!='memory' OR (scope='fleet' AND {fleet_memory_ready}) OR (scope='owner_log' AND {owner_memory_ready}))"
            ),
        };
        let mut stmt = tx.prepare(&format!(
            "SELECT host, CASE WHEN count(*)=count(indexed_at_ms)
               THEN min(indexed_at_ms) END
             FROM source_cursors WHERE {} AND source_kind!='memory_policy' {} GROUP BY host ORDER BY host",
            request.scope.cursor_predicate(),
            memory_cursor_filter,
        ))?;
        stmt.query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<BTreeMap<_, _>>>()?
    };
    tx.commit()?;
    Ok(SearchResponse {
        total,
        hits,
        index_as_of,
    })
}

fn hit_branch_memory() -> String {
    branch_fts(
        Corpus::Fleet,
        "documents_fleet_memory_fts",
        "d.id, d.kind, d.host, d.thread, d.repo, d.path_or_link, d.authored_at_ms, bm25(documents_fleet_memory_fts) AS score, snippet(documents_fleet_memory_fts, 0, '', '', '…', 24) AS excerpt, d.source_key",
    )
}

fn policy_scope_ready(
    conn: &Connection,
    scope: &str,
    expected: Option<&str>,
) -> rusqlite::Result<bool> {
    let Some(expected) = expected else {
        return Ok(false);
    };
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM source_cursors p WHERE p.source_id='memory:policy' AND p.scope=?1 AND p.state='ready' AND p.indexed_cursor=?2) AND NOT EXISTS(SELECT 1 FROM source_cursors m WHERE m.source_kind='memory' AND m.scope=?1 AND m.state!='ready')",
        params![scope, expected], |r| r.get(0))
}

pub fn query_status(conn: &Connection, scope: SearchScope) -> Result<StatusResponse> {
    query_status_with_checks(conn, scope, &MemoryPolicyExpectation::default(), |_| Ok(()))
}

pub fn query_status_with_checks(
    conn: &Connection,
    scope: SearchScope,
    expectation: &MemoryPolicyExpectation,
    check_owner: impl FnOnce(&Connection) -> Result<()>,
) -> Result<StatusResponse> {
    let tx = conn.unchecked_transaction()?;
    let owner_log_ok = scope != SearchScope::FleetAndOwnerLog || check_owner(&tx).is_ok();
    let policy_in_db: bool = tx.query_row(
        "SELECT EXISTS(SELECT 1 FROM source_cursors WHERE source_kind='memory_policy')",
        [],
        |r| r.get(0),
    )?;
    let required = expectation.configured || policy_in_db;
    let fleet_ok =
        !required || policy_scope_ready(&tx, "fleet", expectation.fleet_revision.as_deref())?;
    let owner_ok = scope != SearchScope::FleetAndOwnerLog
        || !required
        || policy_scope_ready(&tx, "owner_log", expectation.owner_revision.as_deref())?;
    let mut hosts = BTreeMap::<String, HostStatus>::new();
    {
        let mut stmt = tx.prepare(&format!(
            "SELECT host, source_id, source_kind, scope, received_cursor, received_at_ms,
                    indexed_cursor, indexed_at_ms, state
             FROM source_cursors WHERE {} AND source_kind!='memory_policy' ORDER BY host, source_id, scope",
            scope.cursor_predicate(),
        ))?;
        let rows = stmt.query_map([], |row| {
            let mut source = SourceStatus {
                source_id: row.get(1)?,
                source_kind: row.get(2)?,
                scope: row.get(3)?,
                received_cursor: row.get(4)?,
                received_at_ms: row.get(5)?,
                indexed_cursor: row.get(6)?,
                indexed_at_ms: row.get(7)?,
                state: row.get(8)?,
                lag_secs: None,
            };
            let policy_ok = match source.scope.as_str() {
                "fleet" => fleet_ok,
                "owner_log" => owner_ok,
                _ => true,
            };
            if (source.source_kind == "owner_log" && !owner_log_ok)
                || (source.source_kind == "memory" && !policy_ok)
            {
                source.received_cursor = None;
                source.received_at_ms = None;
                source.indexed_cursor = None;
                source.indexed_at_ms = None;
                source.state = "unavailable".into();
                source.lag_secs = None;
            } else {
                source.lag_secs = lag(&source);
            }
            Ok((row.get::<_, String>(0)?, source))
        })?;
        for row in rows {
            let (name, source) = row?;
            let host = hosts.entry(name).or_default();
            if source.state != "unavailable" {
                let has_indexed_source = host
                    .sources
                    .iter()
                    .any(|existing| existing.state != "unavailable");
                (host.index_as_of, host.lag_secs) = if !has_indexed_source {
                    (source.indexed_at_ms, source.lag_secs)
                } else {
                    (
                        host.index_as_of
                            .zip(source.indexed_at_ms)
                            .map(|(a, b)| a.min(b)),
                        host.lag_secs.zip(source.lag_secs).map(|(a, b)| a.max(b)),
                    )
                };
            }
            host.sources.push(source);
        }
    }
    if scope == SearchScope::FleetAndOwnerLog
        && !owner_log_ok
        && !hosts
            .values()
            .any(|h| h.sources.iter().any(|s| s.source_kind == "owner_log"))
    {
        hosts
            .entry("owner_log".into())
            .or_default()
            .sources
            .push(SourceStatus {
                source_id: "owner_log".into(),
                source_kind: "owner_log".into(),
                scope: "owner_log".into(),
                received_cursor: None,
                received_at_ms: None,
                indexed_cursor: None,
                indexed_at_ms: None,
                state: "unavailable".into(),
                lag_secs: None,
            });
    }
    if required && (!fleet_ok || !owner_ok) {
        let mut scopes = vec![];
        if !fleet_ok {
            scopes.push("fleet");
        }
        if scope == SearchScope::FleetAndOwnerLog && !owner_ok {
            scopes.push("owner_log");
        }
        for policy_scope in scopes {
            let has_memory = hosts.values().any(|h| {
                h.sources
                    .iter()
                    .any(|s| s.source_kind == "memory" && s.scope == policy_scope)
            });
            if !has_memory {
                let host = hosts.entry("memory-policy".into()).or_default();
                host.sources.push(SourceStatus {
                    source_id: "memory:policy".into(),
                    source_kind: "memory_policy".into(),
                    scope: policy_scope.into(),
                    received_cursor: None,
                    received_at_ms: None,
                    indexed_cursor: None,
                    indexed_at_ms: None,
                    state: "unavailable".into(),
                    lag_secs: None,
                });
            }
        }
    }
    let zero_results = tx.query_row(
        "SELECT COALESCE(sum(zero_results), 0) FROM query_stats WHERE scope=?1",
        [scope.as_str()],
        |row| row.get(0),
    )?;
    tx.commit()?;
    Ok(StatusResponse {
        hosts,
        zero_results,
    })
}

fn lag(source: &SourceStatus) -> Option<i64> {
    let received = source.received_cursor.as_deref()?;
    let indexed = source.indexed_cursor.as_deref()?;
    if received == indexed {
        return Some(0);
    }
    if source.source_kind != "transcript" {
        return None;
    }
    let (received_generation, received_offset) = received.split_once(':')?;
    let (indexed_generation, indexed_offset) = indexed.split_once(':')?;
    if received_generation != indexed_generation
        || received_offset.parse::<u64>().ok()? < indexed_offset.parse::<u64>().ok()?
    {
        return None;
    }
    Some(
        source
            .received_at_ms?
            .saturating_sub(source.indexed_at_ms?)
            .max(0)
            / 1000,
    )
}

/// Replace fleet glossary mappings. The receiver supplies configured entries.
pub fn replace_aliases(conn: &mut Connection, aliases: &[(&str, &str)]) -> Result<()> {
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    write_aliases(&tx, aliases.iter().copied())?;
    tx.commit()?;
    Ok(())
}

pub(crate) fn write_aliases<'a>(
    tx: &Transaction<'_>,
    aliases: impl IntoIterator<Item = (&'a str, &'a str)>,
) -> Result<()> {
    tx.execute("DELETE FROM glossary_aliases", [])?;
    let mut insert = tx.prepare(
        "INSERT INTO glossary_aliases (alias, target) VALUES (?1, ?2)
             ON CONFLICT(alias, target) DO NOTHING",
    )?;
    for (alias, target) in aliases {
        let normalize = |text| {
            redact_metadata(text)
                .split_whitespace()
                .collect::<Vec<_>>()
                .join(" ")
        };
        let alias = normalize(alias).to_ascii_lowercase();
        let target = normalize(target);
        if alias.is_empty() || target.is_empty() {
            continue;
        }
        if alias.chars().take(513).count() > 512 || target.chars().take(513).count() > 512 {
            return Err(invalid("glossary alias or target exceeds 512 characters").into());
        }
        insert.execute(params![alias, target])?;
    }
    Ok(())
}

/// Record a successful document query once. No request content is recorded.
pub fn record_query_stat(
    conn: &mut Connection,
    scope: SearchScope,
    now_ms: i64,
    latency_ms: i64,
    zero_results: bool,
) -> Result<()> {
    if now_ms < 0 || latency_ms < 0 {
        return Err(invalid("search statistics require nonnegative timestamps and latency").into());
    }
    let hour = now_ms - now_ms.rem_euclid(HOUR_MS);
    let tx = conn.transaction_with_behavior(TransactionBehavior::Immediate)?;
    tx.execute(
        "INSERT INTO query_stats VALUES (?1, ?2, ?3, 1, ?4)
         ON CONFLICT(hour_start_ms, scope, latency_ms) DO UPDATE
         SET queries=queries+1, zero_results=zero_results+excluded.zero_results",
        params![hour, scope.as_str(), latency_ms, i64::from(zero_results)],
    )?;
    tx.execute(
        "DELETE FROM query_stats WHERE hour_start_ms<?1",
        [hour - RETENTION_MS],
    )?;
    tx.commit()?;
    Ok(())
}
