//! Bearer-only search over the paired indexer's committed SQLite snapshots.

use std::{
    collections::{BTreeMap, HashMap, HashSet},
    io,
    path::{Path, PathBuf},
    sync::{Mutex, PoisonError},
    time::{Instant, SystemTime, UNIX_EPOCH},
};

use bush_search::{
    owner_log::OwnerLogFreshness,
    query::{
        MemoryPolicyExpectation, SearchRequest, SearchScope, query_status_with_checks,
        search_with_checks,
    },
    schema,
};
use chrono::{DateTime, SecondsFormat};
use percent_encoding::percent_decode_str;
use serde::{Deserialize, Deserializer};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

use crate::{credentials::ct_eq, usable_token};

type Refusal = (u16, &'static str);
const BAD_QUERY: Refusal = (400, "invalid search parameters");
const FORBIDDEN: Refusal = (403, "search scope unavailable");
const STORAGE: Refusal = (503, "search index unavailable");
const BURST: f64 = 20.0;
const HOUR_MS: i64 = 3_600_000;
const RETENTION_MS: i64 = 14 * 24 * HOUR_MS;

pub(crate) const TARGET_LIMIT: usize = 4 * 1024;
pub(crate) const HEADER_LIMIT: usize = 8 * 1024;
pub(crate) const BODY_LIMIT: u64 = 64 * 1024;

#[derive(Clone, Copy)]
pub(crate) enum Route {
    Search,
    Mcp,
}

impl Route {
    pub(crate) fn from_target(target: &str) -> Option<Self> {
        match target.split_once('?').map_or(target, |(path, _)| path) {
            "/api/search" => Some(Self::Search),
            "/mcp" => Some(Self::Mcp),
            _ => None,
        }
    }

    pub(crate) fn label(self) -> &'static str {
        match self {
            Self::Search => "/api/search",
            Self::Mcp => "/mcp",
        }
    }
}

pub(crate) fn matches(target: &str) -> bool {
    Route::from_target(target).is_some()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    db_path: PathBuf,
    #[serde(default)]
    memory_policy: Option<PathBuf>,
    #[serde(default)]
    owner_log_db: Option<PathBuf>,
    #[serde(default)]
    phase: Phase,
    tokens: Vec<TokenConfig>,
}

#[derive(Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Phase {
    #[default]
    FleetOnly,
    Full,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct TokenConfig {
    id: String,
    sha256: String,
    scopes: Vec<Grant>,
}

#[derive(PartialEq, Eq, Deserialize)]
enum Grant {
    #[serde(rename = "search:fleet")]
    Fleet,
    #[serde(rename = "search:owner_log")]
    OwnerLog,
}

pub(crate) struct Token {
    id: String,
    hash: [u8; 32],
    scopes: Vec<Grant>,
}

struct Bucket {
    available: f64,
    updated: Instant,
}

#[derive(Default)]
struct QueryStats {
    latency_ms: u128,
    queries: u64,
    zero_results: i64,
}

type HourlyStats = BTreeMap<(i64, bool), QueryStats>;

pub(crate) struct SearchApi {
    db_path: PathBuf,
    memory_policy: Option<PathBuf>,
    phase: Phase,
    tokens: Vec<Token>,
    buckets: Mutex<HashMap<String, Bucket>>,
    stats: Mutex<HourlyStats>,
    owner_log_freshness: Option<Mutex<OwnerLogFreshness>>,
}

impl SearchApi {
    pub(crate) fn load(path: &Path) -> Result<Self, String> {
        let config: Config = semon_sessions::owner_log::read_private_json(path)
            .map_err(|_| "search config must be valid JSON in a private regular file")?;
        let mut ids = HashSet::new();
        let mut hashes = HashSet::new();
        let mut tokens = Vec::new();
        for TokenConfig { id, sha256, scopes } in config.tokens {
            let mut hash = [0; 32];
            if id.trim().is_empty()
                || !ids.insert(id.clone())
                || hex::decode_to_slice(sha256, &mut hash).is_err()
                || !hashes.insert(hash)
            {
                return Err("invalid or duplicate search token configuration".into());
            }
            tokens.push(Token { id, hash, scopes });
        }
        if config.db_path.as_os_str().is_empty() {
            return Err("search config requires a database path".into());
        }
        if config
            .memory_policy
            .as_ref()
            .is_some_and(|p| p.as_os_str().is_empty())
        {
            return Err("search config memory policy path must not be empty".into());
        }
        let owner_log_freshness = if config.phase == Phase::Full {
            let path = config
                .owner_log_db
                .filter(|path| !path.as_os_str().is_empty())
                .ok_or("full search config requires an owner-log database path")?;
            Some(Mutex::new(OwnerLogFreshness::new(path)))
        } else {
            None
        };
        Ok(Self {
            db_path: config.db_path,
            memory_policy: config.memory_policy,
            phase: config.phase,
            tokens,
            buckets: Mutex::default(),
            stats: Mutex::default(),
            owner_log_freshness,
        })
    }

    pub(crate) fn authenticate(&self, authorization: Option<&str>) -> Option<&Token> {
        let token = authorization?.strip_prefix("Bearer ")?;
        if !usable_token(token) {
            return None;
        }
        let hash = Sha256::digest(token.as_bytes()).into();
        let mut matched = None;
        for candidate in &self.tokens {
            if ct_eq(&hash, &candidate.hash) {
                matched = Some(candidate);
            }
        }
        matched
    }

    pub(crate) fn take_request(&self, token: &Token) -> bool {
        let mut buckets = self.buckets.lock().unwrap_or_else(PoisonError::into_inner);
        let now = Instant::now();
        let bucket = buckets.entry(token.id.clone()).or_insert(Bucket {
            available: BURST,
            updated: now,
        });
        // Refill one request per second (60 per minute).
        bucket.available = (bucket.available + (now - bucket.updated).as_secs_f64()).min(BURST);
        bucket.updated = now;
        if bucket.available < 1.0 {
            return false;
        }
        bucket.available -= 1.0;
        true
    }

    fn execute(&self, token: &Token, args: &Arguments) -> Result<Value, Refusal> {
        let owner = args.scope == SearchScope::FleetAndOwnerLog;
        if !token.scopes.contains(&Grant::Fleet)
            || (owner && (self.phase != Phase::Full || !token.scopes.contains(&Grant::OwnerLog)))
        {
            return Err(FORBIDDEN);
        }
        let request = args.request()?;
        let started = Instant::now();
        let db = schema::open_read_only(&self.db_path).map_err(|_| STORAGE)?;
        let expectation =
            self.memory_policy
                .as_ref()
                .map_or_else(MemoryPolicyExpectation::default, |path| {
                    let revisions = bush_search::memory::verified_policy_revisions(path).ok();
                    MemoryPolicyExpectation {
                        configured: true,
                        fleet_revision: revisions.as_ref().map(|r| r.0.clone()),
                        owner_revision: revisions.map(|r| r.1),
                    }
                });
        let Some(request) = request else {
            let mut status = query_status_with_checks(&db, args.scope, &expectation, |index_db| {
                self.check_owner_freshness(owner, index_db)
            })
            .map_err(|_| STORAGE)?;
            status.zero_results += self
                .recent_stats(current_hour())
                .iter()
                .filter(|((_, included_owner), _)| *included_owner == owner)
                .map(|(_, stats)| stats.zero_results)
                .sum::<i64>();
            return serde_json::to_value(status).map_err(|_| STORAGE);
        };

        let response = search_with_checks(&db, &request, &expectation, |index_db| {
            self.check_owner_freshness(owner, index_db)
        })
        .map_err(|error| {
            if error
                .downcast_ref::<io::Error>()
                .is_some_and(|error| error.kind() == io::ErrorKind::InvalidInput)
            {
                BAD_QUERY
            } else {
                STORAGE
            }
        })?;
        let hour = current_hour();
        {
            let mut recent = self.recent_stats(hour);
            let stats = recent.entry((hour, owner)).or_default();
            stats.latency_ms += started.elapsed().as_millis();
            stats.queries += 1;
            stats.zero_results += i64::from(response.total == 0);
        }
        let hits: Vec<_> = response
            .hits
            .into_iter()
            .map(|hit| {
                json!({
                    "kind": hit.kind,
                    "host": hit.host,
                    "thread": hit.thread,
                    "path_or_link": hit.path_or_link,
                    "date": utc_timestamp(hit.authored_at_ms),
                    "snippet": hit.snippet,
                    "score": hit.score,
                })
            })
            .collect();
        let index_as_of: BTreeMap<_, _> = response
            .index_as_of
            .into_iter()
            .map(|(host, watermark)| (host, utc_timestamp(watermark)))
            .collect();
        Ok(json!({"hits": hits, "total": response.total, "index_as_of": index_as_of}))
    }

    fn check_owner_freshness(
        &self,
        owner: bool,
        index_db: &rusqlite::Connection,
    ) -> bush_search::Result<()> {
        if owner {
            let freshness = self
                .owner_log_freshness
                .as_ref()
                .ok_or_else(|| io::Error::other("owner-log freshness guard is unavailable"))?;
            freshness
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .ensure_reconciled(index_db)?;
        }
        Ok(())
    }

    fn recent_stats(&self, hour: i64) -> std::sync::MutexGuard<'_, HourlyStats> {
        let mut stats = self.stats.lock().unwrap_or_else(PoisonError::into_inner);
        // The cutoff is inclusive, as in the on-disk hourly aggregates.
        while stats
            .first_key_value()
            .is_some_and(|((start, _), _)| *start < hour - RETENTION_MS)
        {
            stats.pop_first();
        }
        stats
    }

    pub(crate) fn http_search(&self, token: &Token, target: &str) -> Result<Value, Refusal> {
        let (_, query) = target.split_once('?').ok_or(BAD_QUERY)?;
        self.execute(token, &Arguments::from_query(query)?)
    }

    pub(crate) fn mcp(&self, token: &Token, body: &[u8]) -> Value {
        if body.trim_ascii_start().starts_with(b"[") {
            return rpc_error(Value::Null, -32600, "Invalid Request");
        }
        let rpc: Rpc = match serde_json::from_slice(body) {
            Ok(rpc) => rpc,
            Err(error) if error.is_syntax() || error.is_eof() => {
                return rpc_error(Value::Null, -32700, "Parse error");
            }
            Err(_) => return rpc_error(Value::Null, -32600, "Invalid Request"),
        };
        if rpc.jsonrpc != "2.0"
            || !(rpc.id.is_null() || rpc.id.is_string() || rpc.id.is_number())
            || !(rpc.params.is_null() || rpc.params.is_object() || rpc.params.is_array())
            || rpc.method.is_empty()
        {
            return rpc_error(Value::Null, -32600, "Invalid Request");
        }
        let result = match rpc.method.as_str() {
            "initialize" => {
                let version = match rpc.params.get("protocolVersion").and_then(Value::as_str) {
                    Some("2025-06-18") => "2025-06-18",
                    _ => "2025-11-25",
                };
                json!({
                    "protocolVersion": version,
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "semon-search", "version": env!("CARGO_PKG_VERSION")},
                })
            }
            "ping" => json!({}),
            "tools/list" => json!({"tools": [{
                "name": "search",
                "description": "Search indexed session text or inspect the index status for an authorized scope.",
                "inputSchema": search_tool_schema(),
            }]}),
            "tools/call" => {
                if !rpc.params.is_object() {
                    return rpc_error(rpc.id, -32602, "Invalid params");
                }
                let Ok(call) = serde_json::from_value::<ToolCall>(rpc.params) else {
                    return rpc_error(rpc.id, -32602, "Invalid params");
                };
                if call.name != "search" {
                    return rpc_error(rpc.id, -32601, "Tool not found");
                }
                if !call.arguments.is_object() {
                    return rpc_error(rpc.id, -32602, "Invalid params");
                }
                let Ok(args) = serde_json::from_value(call.arguments) else {
                    return rpc_error(rpc.id, -32602, "Invalid params");
                };
                let response = match self.execute(token, &args) {
                    Ok(response) => response,
                    Err((400, message)) => return rpc_error(rpc.id, -32602, message),
                    Err((403, message)) => return rpc_error(rpc.id, -32003, message),
                    Err((_, message)) => return rpc_error(rpc.id, -32603, message),
                };
                json!({
                    "content": [{"type": "text", "text": response.to_string()}],
                    "structuredContent": response,
                })
            }
            _ => return rpc_error(rpc.id, -32601, "Method not found"),
        };
        json!({"jsonrpc": "2.0", "id": rpc.id, "result": result})
    }
}

fn current_hour() -> i64 {
    let seconds = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs() as i64;
    seconds.div_euclid(3600) * HOUR_MS
}

fn utc_timestamp(ms: Option<i64>) -> Option<String> {
    ms.and_then(DateTime::from_timestamp_millis)
        .map(|date| date.to_rfc3339_opts(SecondsFormat::AutoSi, true))
}

const KINDS: &[&str] = &[
    "user",
    "assistant",
    "tool_call",
    "owner_log",
    "wb_msg",
    "memory",
    "kb",
    "glossary",
];

#[derive(Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct Arguments {
    #[serde(default, deserialize_with = "non_null")]
    query: Option<String>,
    #[serde(default, deserialize_with = "non_null")]
    kind: Option<String>,
    #[serde(default, deserialize_with = "non_null")]
    host: Option<String>,
    #[serde(default, deserialize_with = "non_null")]
    thread: Option<String>,
    #[serde(default, deserialize_with = "non_null")]
    repo: Option<String>,
    #[serde(default, deserialize_with = "non_null")]
    since: Option<i64>,
    #[serde(default, deserialize_with = "non_null")]
    limit: Option<u8>,
    #[serde(default)]
    scope: SearchScope,
    #[serde(default, deserialize_with = "non_null")]
    status: Option<bool>,
}

fn non_null<'de, T: Deserialize<'de>, D: Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<T>, D::Error> {
    T::deserialize(deserializer).map(Some)
}

impl Arguments {
    fn from_query(query: &str) -> Result<Self, Refusal> {
        let mut params = serde_json::Map::new();
        for part in query.split('&') {
            let (name, value) = part.split_once('=').ok_or(BAD_QUERY)?;
            let name = decode(name)?;
            let value = decode(value)?;
            let (name, value) = match name.as_str() {
                "q" => ("query".into(), json!(value)),
                "query" => return Err(BAD_QUERY),
                "since" | "limit" => (name, json!(value.parse::<i64>().map_err(|_| BAD_QUERY)?)),
                "status" if value == "1" => (name, json!(true)),
                _ => (name, json!(value)),
            };
            if params.insert(name, value).is_some() {
                return Err(BAD_QUERY);
            }
        }
        serde_json::from_value(Value::Object(params)).map_err(|_| BAD_QUERY)
    }

    fn request(&self) -> Result<Option<SearchRequest<'_>>, Refusal> {
        let filters = [&self.kind, &self.host, &self.thread, &self.repo];
        if let Some(status) = self.status {
            if !status
                || self.query.is_some()
                || filters.iter().any(|filter| filter.is_some())
                || self.since.is_some()
                || self.limit.is_some()
            {
                return Err(BAD_QUERY);
            }
            return Ok(None);
        }
        let query = self.query.as_deref().ok_or(BAD_QUERY)?;
        if query.trim().is_empty()
            || query.contains('\0')
            || query.chars().take(513).count() > 512
            || self
                .kind
                .as_deref()
                .is_some_and(|kind| !KINDS.contains(&kind))
            || self.limit.is_some_and(|limit| !(1..=50).contains(&limit))
            || filters.iter().any(|filter| {
                filter.as_ref().is_some_and(|text| {
                    text.trim().is_empty() || text.chars().any(char::is_control)
                })
            })
        {
            return Err(BAD_QUERY);
        }
        Ok(Some(SearchRequest {
            query,
            scope: self.scope,
            kind: self.kind.as_deref(),
            host: self.host.as_deref(),
            thread: self.thread.as_deref(),
            repo: self.repo.as_deref(),
            since: self.since,
            limit: self.limit,
        }))
    }
}

fn decode(text: &str) -> Result<String, Refusal> {
    for (index, _) in text.match_indices('%') {
        if !text
            .as_bytes()
            .get(index + 1..index + 3)
            .is_some_and(|pair| pair.iter().all(u8::is_ascii_hexdigit))
        {
            return Err(BAD_QUERY);
        }
    }
    percent_decode_str(&text.replace('+', " "))
        .decode_utf8()
        .map(|decoded| decoded.into_owned())
        .map_err(|_| BAD_QUERY)
}

#[derive(Deserialize)]
struct Rpc {
    jsonrpc: String,
    #[serde(default)]
    id: Value,
    method: String,
    #[serde(default)]
    params: Value,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct ToolCall {
    name: String,
    #[serde(default)]
    arguments: Value,
}

fn rpc_error(id: Value, code: i32, message: &str) -> Value {
    json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
}

/// Input contract shared by the receiver and the stdio search tool.
pub fn search_tool_schema() -> Value {
    json!({
        "type": "object",
        "properties": {
            "query": {"type": "string", "minLength": 1, "maxLength": 512, "description": "Plain text search terms."},
            "kind": {"type": "string", "enum": KINDS},
            "host": {"type": "string", "minLength": 1},
            "thread": {"type": "string", "minLength": 1},
            "repo": {"type": "string", "minLength": 1},
            "since": {"type": "integer", "description": "Inclusive UTC epoch milliseconds."},
            "limit": {"type": "integer", "minimum": 1, "maximum": 50, "default": 10},
            "scope": {"type": "string", "enum": ["fleet", "fleet_and_owner_log"], "default": "fleet"},
            "status": {"type": "boolean", "const": true}
        },
        "oneOf": [
            {"required": ["query"], "not": {"required": ["status"]}},
            {
                "required": ["status"],
                "not": {"anyOf": [
                    {"required": ["query"]}, {"required": ["kind"]}, {"required": ["host"]},
                    {"required": ["thread"]}, {"required": ["repo"]}, {"required": ["since"]},
                    {"required": ["limit"]}
                ]}
            }
        ],
        "additionalProperties": false
    })
}
