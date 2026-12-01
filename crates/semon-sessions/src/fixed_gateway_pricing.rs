//! Qualify fixed Codex responses against one complete origin-local feed read.
mod feed;
#[cfg(test)]
mod tests;

use std::{
    collections::{BTreeMap, BTreeSet},
    io,
    path::Path,
    time::{Duration, Instant},
};

use rusqlite::{Connection, OpenFlags};
use semon_asi::input::encode_component;
use serde::{Deserialize, Serialize};

use crate::{
    events::{BillingUsage, store},
    origin_projection::completed_warehouse_incarnation,
    storage::{Namespace, sqlite},
};
use feed::{NS_PER_MS, Tier, fixed_model};

#[derive(Deserialize)]
pub struct Candidate {
    session_uid: String,
    step_uid: String,
    identity: Vec<String>,
    model_key: String,
    execution_ms: i64,
    input_tokens: u64,
    output_tokens: u64,
    cache_read_tokens: u64,
    cache_write_5m_tokens: u64,
    cache_write_1h_tokens: u64,
    web_search_requests: u64,
    prompt_size_tokens: u64,
    speed: Option<String>,
    service_tier: Option<String>,
}

impl Candidate {
    fn model(&self, namespace: &str, cutoff_ms: i64) -> Option<&str> {
        let model = fixed_model(&self.model_key)?;
        let harness = match self.identity.as_slice() {
            [_, _, _, _] => "codex",
            [_] => "claude",
            _ => return None,
        };
        let local = format!("{}/{harness}/", encode_component(namespace));
        let identity = self
            .identity
            .iter()
            .map(|id| encode_component(id))
            .collect::<Vec<_>>()
            .join("/");
        let expected = format!("{}/s/{harness}/{identity}", self.session_uid);
        (self
            .session_uid
            .strip_prefix(&local)
            .is_some_and(|id| !id.is_empty() && !id.contains('/'))
            && self.step_uid == expected
            && self
                .identity
                .iter()
                .all(|id| !id.is_empty() && id.len() <= 4096)
            && self.execution_ms >= cutoff_ms
            && self.prompt_size_tokens == self.input_tokens.checked_add(self.cache_read_tokens)?
            && self.cache_write_5m_tokens == 0
            && self.cache_write_1h_tokens == 0
            && self.web_search_requests == 0)
            .then_some(model)
    }

    fn counters(&self) -> (u64, u64, u64) {
        (
            self.input_tokens,
            self.output_tokens,
            self.cache_read_tokens,
        )
    }

    fn qualifies(&self, execution: &feed::Execution, model: &str, mapping: &feed::Mapping) -> bool {
        if execution.model != model
            || !mapping.qualified(model, execution.at_ns)
            || (execution.input, execution.output, execution.cache_read) != self.counters()
        {
            return false;
        }
        let fast = matches!(execution.tier, Tier::Priority);
        let speed_matches = match self.speed.as_deref() {
            None => true,
            Some("standard") => !fast,
            Some("fast") => fast,
            _ => false,
        };
        let tier_matches = match self.service_tier.as_deref() {
            None => true,
            Some("default" | "standard") => !fast,
            Some("priority") => fast,
            _ => false,
        };
        speed_matches && tier_matches
    }
}

#[derive(Serialize)]
pub struct Evidence {
    cutoff_ns: i64,
    revision: i64,
    map_sha256: String,
    matched: BTreeMap<usize, Execution>,
}

#[derive(Serialize)]
struct Execution {
    execution_ms: i64,
    tier: Tier,
}

/// Advance the prospective cursor, then evaluate the supplied published ASI
/// steps from a single feed snapshot and one read-only Event Index snapshot.
pub fn qualify(
    index: &Path,
    namespace: &str,
    checkpoint: &str,
    map: &Path,
    credential: &Path,
    candidates: &[Option<Candidate>],
) -> io::Result<Evidence> {
    let incarnation = completed_warehouse_incarnation(checkpoint, namespace).map_err(|_| {
        io::Error::other("fixed-route evidence requires a completed ASI warehouse snapshot")
    })?;
    let (mapping, feed) = feed::read(index, map, credential)?;
    let cutoff_ns = feed.cutoff_ns;
    let cutoff_ms =
        cutoff_ns.div_euclid(NS_PER_MS) + i64::from(cutoff_ns.rem_euclid(NS_PER_MS) != 0);
    let mut eligible = Vec::new();
    let mut seen = BTreeSet::new();
    for (ordinal, candidate) in candidates.iter().enumerate() {
        let Some(candidate) = candidate else { continue };
        let Some(model) = candidate.model(namespace, cutoff_ms) else {
            continue;
        };
        if !seen.insert(&candidate.step_uid) {
            return Err(io::Error::other("duplicate ASI response step"));
        }
        eligible.push((ordinal, candidate, model));
    }

    let native = if eligible.is_empty() {
        BTreeMap::new()
    } else {
        qualify_native(index, &incarnation, cutoff_ms, &eligible).map_err(|_| {
            io::Error::other("local Event Index qualification failed or exceeded its read limit")
        })?
    };
    let mut by_pair = BTreeMap::new();
    for (ordinal, pair) in &native {
        by_pair
            .entry(pair)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(*ordinal));
    }
    let mut matched = BTreeMap::new();
    for (ordinal, candidate, model) in eligible {
        let Some(pair) = native.get(&ordinal) else {
            continue;
        };
        if by_pair.get(pair) != Some(&Some(ordinal)) {
            continue;
        }
        let Some(execution) = feed.lookup(&pair.0, &pair.1)? else {
            continue;
        };
        if candidate.qualifies(&execution, model, &mapping) {
            matched.insert(
                ordinal,
                Execution {
                    execution_ms: execution.at_ns.div_euclid(NS_PER_MS),
                    tier: execution.tier,
                },
            );
        }
    }
    Ok(Evidence {
        cutoff_ns,
        revision: feed.revision,
        map_sha256: mapping.digest,
        matched,
    })
}

type Pair = (String, String);

struct NativeResponse {
    path: String,
    offset: u64,
    identity: String,
    model: Option<String>,
    timestamp: i64,
    owner: String,
}

fn qualify_native(
    index: &Path,
    incarnation: &str,
    cutoff_ms: i64,
    candidates: &[(usize, &Candidate, &str)],
) -> rusqlite::Result<BTreeMap<usize, Pair>> {
    let db = Connection::open_with_flags(
        index,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NOFOLLOW,
    )?;
    db.execute_batch("BEGIN DEFERRED")?;
    store::require_current_sql(&db)?;
    let local = Namespace::new("local").map_err(|_| rusqlite::Error::InvalidQuery)?;
    sqlite::qualify(&db, &local).map_err(|_| rusqlite::Error::InvalidQuery)?;
    let current: String = db.query_row(
        "SELECT value FROM meta WHERE key='incarnation'",
        [],
        |row| row.get(0),
    )?;
    if current != incarnation {
        return Err(rusqlite::Error::InvalidQuery);
    }
    let deadline = Instant::now() + Duration::from_secs(5);
    db.progress_handler(1000, Some(move || Instant::now() >= deadline));

    let pairs: BTreeSet<_> = candidates
        .iter()
        .filter_map(|(_, candidate, _)| match candidate.identity.as_slice() {
            [_, session, _, response] => Some((session, response)),
            _ => None,
        })
        .collect();
    let observations = if pairs.is_empty() {
        BTreeMap::new()
    } else {
        codex_responses(&db, cutoff_ms, &pairs)?
    };
    let mut matched = BTreeMap::new();
    for (ordinal, candidate, _) in candidates {
        match candidate.identity.as_slice() {
            [_, session, _, response] => {
                let pair = (session.clone(), response.clone());
                let Some(Some(native)) = observations.get(&pair) else {
                    continue;
                };
                if native.identity == json(&candidate.identity)?
                    && native.model.as_deref() == Some(candidate.model_key.as_str())
                    && native.timestamp == candidate.execution_ms
                    && owner_matches(candidate, &native.owner)
                    && store::warehouse_codex_response_agrees(
                        &db,
                        &native.path,
                        native.offset,
                        &native.identity,
                        candidate.counters(),
                    )?
                {
                    matched.insert(*ordinal, pair);
                }
            }
            [message] => {
                if let Some(session) = claude_session(&db, candidate, message, cutoff_ms)? {
                    matched.insert(*ordinal, (session, message.clone()));
                }
            }
            _ => {}
        }
    }
    Ok(matched)
}

fn json(value: &impl Serialize) -> rusqlite::Result<String> {
    serde_json::to_string(value)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))
}

/// A missing map key means no admitted native record. A null value means
/// several current native observations claimed the same gateway pair.
fn codex_responses(
    db: &Connection,
    cutoff_ms: i64,
    pairs: &BTreeSet<(&String, &String)>,
) -> rusqlite::Result<BTreeMap<Pair, Option<NativeResponse>>> {
    let mut stmt = db.prepare(
        "WITH pairs AS MATERIALIZED (
             SELECT json_extract(value,'$[0]') AS session, json_extract(value,'$[1]') AS response
             FROM json_each(?2)
         )
         SELECT p.session,p.response,c.path,u.pos,u.message_id,u.model,u.ts,d.native_id
         FROM warehouse_current c JOIN warehouse_source w USING(source)
         JOIN lineage_member m USING(source)
         JOIN lineage_group g ON g.id=m.component
         JOIN dim_session d ON d.source=g.owner
         CROSS JOIN fact_usage_observation u ON u.source=c.source
         CROSS JOIN pairs p
         WHERE w.origin='local' AND w.harness='codex' AND u.kind='accepted_response'
           AND u.accepted AND u.ts>=?1 AND u.item=0
           AND p.session=json_extract(u.message_id,'$[1]')
           AND p.response=json_extract(u.message_id,'$[3]')",
    )?;
    let mut rows = stmt.query(rusqlite::params![cutoff_ms, json(pairs)?])?;
    let mut observations = BTreeMap::new();
    while let Some(row) = rows.next()? {
        let pair = (row.get(0)?, row.get(1)?);
        let native = NativeResponse {
            path: row.get(2)?,
            offset: u64::try_from(row.get::<_, i64>(3)?)
                .map_err(|_| rusqlite::Error::InvalidQuery)?,
            identity: row.get(4)?,
            model: row.get(5)?,
            timestamp: row.get(6)?,
            owner: row.get(7)?,
        };
        observations
            .entry(pair)
            .and_modify(|entry| *entry = None)
            .or_insert(Some(native));
    }
    Ok(observations)
}

fn owner_matches(candidate: &Candidate, owner: &str) -> bool {
    candidate
        .session_uid
        .rsplit_once('/')
        .is_some_and(|(_, id)| id == encode_component(owner))
}

/// Claude Code can repeat an assistant message while streaming. Use the
/// latest usage for that message within its admitted source, and decline a
/// message claimed by more than one source.
fn claude_session(
    db: &Connection,
    candidate: &Candidate,
    message: &str,
    cutoff_ms: i64,
) -> rusqlite::Result<Option<String>> {
    let mut statement = db.prepare_cached(
        "WITH usage AS (
           SELECT u.source,u.pos,u.block,u.message_id,u.billing,u.model,u.ts,
                  row_number() OVER (
                    PARTITION BY u.source ORDER BY u.pos DESC,u.block DESC,u.occurrence DESC
                  ) AS latest
           FROM fact_usage_observation u
           JOIN warehouse_current c USING(source)
           JOIN warehouse_source w USING(source)
           JOIN warehouse_prefix p ON p.source=u.source AND NOT p.superseded AND u.pos<p.pos
           WHERE u.kind='per_response' AND u.item=0 AND u.message_id=?1
             AND w.origin='local' AND w.harness='claude'
         )
         SELECT d.native_id,s.native_id,u.model,u.ts,u.billing
         FROM usage u
         JOIN lineage_member m ON m.source=u.source
         JOIN lineage_group g ON g.id=m.component
         JOIN dim_session d ON d.source=g.owner
         LEFT JOIN fact_record r ON r.source=u.source AND r.pos=u.pos AND r.block=u.block
           AND r.kind='assistant' AND r.message_id=u.message_id
         LEFT JOIN fact_session_observation s ON s.source=r.source AND s.pos=r.pos
           AND s.block=r.block AND s.kind='session-id'
         WHERE u.latest=1 LIMIT 2",
    )?;
    let mut rows = statement.query([message])?;
    let Some(row) = rows.next()? else {
        return Ok(None);
    };
    let owner: String = row.get(0)?;
    let session: Option<String> = row.get(1)?;
    let model: Option<String> = row.get(2)?;
    let timestamp: Option<i64> = row.get(3)?;
    let billing: Option<String> = row.get(4)?;
    if rows.next()?.is_some()
        || !owner_matches(candidate, &owner)
        || model.as_deref() != Some(candidate.model_key.as_str())
        || timestamp != Some(candidate.execution_ms)
        || candidate.execution_ms < cutoff_ms
    {
        return Ok(None);
    }
    let (Some(session), Some(billing)) = (session, billing) else {
        return Ok(None);
    };
    let billing: BillingUsage =
        serde_json::from_str(&billing).map_err(|_| rusqlite::Error::InvalidQuery)?;
    Ok(
        ((billing.input, billing.output, billing.cache_read) == candidate.counters()
            && billing.cache_write_5m == 0
            && billing.cache_write_1h == 0
            && billing.web_search_requests == 0
            && billing.speed == candidate.speed
            && billing.service_tier == candidate.service_tier)
            .then_some(session),
    )
}
