//! The owner log has its own bearer credentials and HTTP API.
use std::collections::BTreeMap;

use percent_encoding::percent_decode_str;
use semon_sessions::owner_log::{Kind, normalize_timestamp};
use serde::Deserialize;
use serde_json::json;

use crate::{
    owner_log_store::{List, Range, Scope, Store, now},
    receiver::Reply,
    wire::OWNER_LOG_BATCH_LIMIT,
};

const SCHEMA: &str = "semon-owner-log/v1";
const ROOT: &str = "/api/owner-log";
pub(crate) const PRIVACY_BODY_LIMIT: u64 = 4096;

pub(crate) type Refusal = (u16, &'static str);
const BAD_QUERY: Refusal = (400, "invalid owner-log query");
const UNAUTHORIZED: Refusal = (401, "request refused");
const FORBIDDEN: Refusal = (403, "owner-log scope required");
const NOT_FOUND: Refusal = (404, "unknown owner-log endpoint or entry");
const STORAGE: Refusal = (500, "owner-log storage unavailable");

pub(crate) fn matches(target: &str) -> bool {
    let path = target.split_once('?').map_or(target, |(path, _)| path);
    path == ROOT || path.starts_with("/api/owner-log/")
}

enum Route<'a> {
    List(&'a str),
    Show(&'a str),
    Privacy(&'a str),
    Gaps(&'a str),
}

pub(crate) struct Request<'a> {
    route: Route<'a>,
    read_private: bool,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Privacy {
    private: bool,
}

impl<'a> Request<'a> {
    pub(crate) fn authorize(
        store: &Store,
        method: &str,
        target: &'a str,
        authorization: Option<&str>,
    ) -> Result<Self, Refusal> {
        let scopes = store.scopes(authorization).ok_or(UNAUTHORIZED)?;
        let read_private = scopes.contains(&Scope::ReadPrivate);
        let can_read = read_private || scopes.contains(&Scope::Read);
        let (path, query) = target.split_once('?').unwrap_or((target, ""));
        let path = path.strip_prefix(ROOT).ok_or(NOT_FOUND)?;
        let route = match (method, path) {
            ("GET", "/entries") => Route::List(query),
            ("GET", "/gaps") => Route::Gaps(query),
            _ => {
                let tail = path.strip_prefix("/entries/").ok_or(NOT_FOUND)?;
                match (method, tail.strip_suffix("/privacy")) {
                    ("PUT", Some(id)) if valid_id(id) => Route::Privacy(id),
                    ("GET", None) if valid_id(tail) => Route::Show(tail),
                    _ => return Err(NOT_FOUND),
                }
            }
        };
        let permitted = if matches!(route, Route::Privacy(_)) {
            scopes.contains(&Scope::MarkPrivate)
        } else {
            can_read
        };
        if !permitted {
            return Err(FORBIDDEN);
        }
        Ok(Self {
            route,
            read_private,
        })
    }

    pub(crate) fn has_body(&self) -> bool {
        matches!(self.route, Route::Privacy(_))
    }

    pub(crate) fn answer(self, store: &Store, body: &[u8]) -> Result<Reply, Refusal> {
        let generated = now();
        let response = match self.route {
            Route::List(query) => {
                let query = query_parameters(query)?;
                let allow_private = match get(&query, "includePrivate") {
                    None => self.read_private,
                    Some("false") => false,
                    Some("true") if self.read_private => true,
                    Some("true") => return Err(FORBIDDEN),
                    Some(_) => return Err(BAD_QUERY),
                };
                let page = store
                    .list(&list_parameters(&query)?, allow_private)
                    .map_err(|_| STORAGE)?;
                json!({
                    "schema": SCHEMA,
                    "generatedAt": generated,
                    "latestCapturedAt": page.latest,
                    "nextCursor": page.next.map(encode_cursor),
                    "gapCount": page.gap_count,
                    "entries": page.entries,
                })
            }
            Route::Show(id) => {
                let entry = store
                    .show(id, self.read_private)
                    .map_err(|_| STORAGE)?
                    .ok_or(NOT_FOUND)?;
                json!({"schema": SCHEMA, "generatedAt": generated, "entry": entry})
            }
            Route::Privacy(id) => {
                let privacy: Privacy = serde_json::from_slice(body)
                    .map_err(|_| (400, "invalid owner-log privacy body"))?;
                if !store
                    .mark(id, privacy.private, &generated)
                    .map_err(|_| STORAGE)?
                {
                    return Err(NOT_FOUND);
                }
                json!({"schema": SCHEMA, "entryId": id, "private": privacy.private, "updatedAt": generated})
            }
            Route::Gaps(query) => {
                let range = range(&query_parameters(query)?)?;
                let gaps = store.gaps(range).map_err(|_| STORAGE)?;
                json!({"schema": SCHEMA, "generatedAt": generated, "gaps": gaps})
            }
        };
        Ok(Reply::new(200, response))
    }
}

fn valid_id(id: &str) -> bool {
    id.strip_prefix("ol_").is_some_and(|suffix| {
        suffix.len() == 24
            && suffix
                .bytes()
                .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
    })
}

fn encode_cursor((at, id): (i64, String)) -> String {
    hex::encode(format!("{at}/{id}"))
}

fn decode_cursor(cursor: &str) -> Result<(i64, String), Refusal> {
    let decoded =
        String::from_utf8(hex::decode(cursor).map_err(|_| BAD_QUERY)?).map_err(|_| BAD_QUERY)?;
    let (at, id) = decoded.split_once('/').ok_or(BAD_QUERY)?;
    if !valid_id(id) {
        return Err(BAD_QUERY);
    }
    Ok((at.parse().map_err(|_| BAD_QUERY)?, id.to_owned()))
}

fn query_parameters(query: &str) -> Result<BTreeMap<String, String>, Refusal> {
    let decode = |text: &str| {
        percent_decode_str(&text.replace('+', " "))
            .decode_utf8()
            .map(|text| text.into_owned())
            .map_err(|_| BAD_QUERY)
    };
    let mut params = BTreeMap::new();
    for item in query.split('&').filter(|item| !item.is_empty()) {
        let (key, value) = item.split_once('=').ok_or(BAD_QUERY)?;
        if params.insert(decode(key)?, decode(value)?).is_some() {
            return Err(BAD_QUERY);
        }
    }
    Ok(params)
}

fn get<'a>(query: &'a BTreeMap<String, String>, name: &str) -> Option<&'a str> {
    query.get(name).map(String::as_str)
}

fn range(query: &BTreeMap<String, String>) -> Result<Range, Refusal> {
    let bound = |name| {
        get(query, name)
            .map(|text| normalize_timestamp(text).map(|(_, ms)| ms).ok_or(BAD_QUERY))
            .transpose()
    };
    let limit = get(query, "limit")
        .map_or(Ok(50), str::parse)
        .map_err(|_| BAD_QUERY)?;
    if !(1..=OWNER_LOG_BATCH_LIMIT).contains(&limit) {
        return Err(BAD_QUERY);
    }
    Ok(Range {
        since: bound("since")?,
        until: bound("until")?,
        limit,
    })
}

fn list_parameters(query: &BTreeMap<String, String>) -> Result<List, Refusal> {
    let ids_json = if let Some(ids) = get(query, "ids") {
        let ids: Vec<_> = ids.split(',').take(OWNER_LOG_BATCH_LIMIT + 1).collect();
        if ids.len() > OWNER_LOG_BATCH_LIMIT {
            return Err(BAD_QUERY);
        }
        Some(json!(ids).to_string())
    } else {
        None
    };
    Ok(List {
        range: range(query)?,
        fts: get(query, "q").and_then(fts_query),
        kind: get(query, "kind")
            .map(|value| Kind::parse(value).ok_or(BAD_QUERY))
            .transpose()?,
        ids_json,
        cursor: get(query, "cursor").map(decode_cursor).transpose()?,
    })
}

fn fts_query(query: &str) -> Option<String> {
    let terms = query
        .replace('\0', " ")
        .split_whitespace()
        .map(|term| format!("\"{}\"", term.replace('"', "\"\"")))
        .collect::<Vec<_>>()
        .join(" ");
    (!terms.is_empty()).then_some(terms)
}
