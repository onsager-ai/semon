//! Read-only Magpie billing metadata. The public response uses allowlisted
//! fields and never includes gateway identities or the credential header.
use std::{
    collections::BTreeMap,
    env,
    io::Read,
    path::PathBuf,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
    },
    thread,
    time::{Duration, Instant},
};

use chrono::{DateTime, Days, NaiveDate, Utc};
use reqwest::{
    Url,
    blocking::Client,
    header::{HeaderName, HeaderValue},
};
use serde_json::{Value, json};

const USAGE_URL: &str = "https://onsager-magpie.fly.dev/v1/magpie/usage/requests";
const QUOTAS_PATH: &str = "/v1/magpie/quotas";
const MAX_BODY: usize = 2 * 1024 * 1024;
const PAGE_SIZE: usize = 500;
const TTL: Duration = Duration::from_secs(60);

const TODAY_PAGES: usize = 100;
const REFRESH_PAGES: usize = 3;
const PAGE_WORKERS: usize = 4;

#[derive(Default)]
pub(crate) struct Cache(Arc<Mutex<CacheState>>);

#[derive(Default)]
struct CacheState {
    entry: Option<CacheEntry>,
    refreshing: bool,
}

struct CacheEntry {
    date: NaiveDate,
    completed: Instant,
    billing: Arc<Billing>,
    overlay: Overlay,
}

impl CacheEntry {
    fn new(date: NaiveDate, billing: Arc<Billing>, overlay: Overlay) -> Self {
        Self {
            date,
            completed: Instant::now(),
            billing,
            overlay,
        }
    }
}

struct Refresh {
    state: Arc<Mutex<CacheState>>,
    date: NaiveDate,
    previous: Arc<Billing>,
}

impl Drop for Refresh {
    fn drop(&mut self) {
        if let Ok(mut state) = self.state.lock() {
            if let Some(entry) = state.entry.as_mut().filter(|entry| {
                entry.date == self.date && Arc::ptr_eq(&entry.billing, &self.previous)
            }) {
                entry.completed = Instant::now();
            }
            state.refreshing = false;
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) enum Overlay {
    Applied(DateTime<Utc>),
    Absent(&'static str),
}

impl Overlay {
    fn fetched(complete: bool) -> Self {
        if complete {
            Self::Applied(Utc::now())
        } else {
            Self::Absent("unavailable")
        }
    }

    pub(crate) fn fields(self) -> (Option<String>, Option<&'static str>) {
        match self {
            Self::Applied(at) => (
                Some(at.to_rfc3339_opts(chrono::SecondsFormat::Millis, true)),
                None,
            ),
            Self::Absent(reason) => (None, Some(reason)),
        }
    }

    pub(crate) fn stale_at(self, now_ms: i64) -> Option<bool> {
        match self {
            Self::Applied(at) => {
                Some(now_ms.saturating_sub(at.timestamp_millis()) >= TTL.as_millis() as i64)
            }
            Self::Absent(_) => None,
        }
    }

    pub(crate) fn apply(self, report: &mut Value) {
        let (as_of, reason) = self.fields();
        report["overlay_as_of"] = json!(as_of);
        report["overlay_reason"] = json!(reason);
    }
}

impl Cache {
    /// Read the already cached overlay without resolving credentials or starting a refresh.
    pub(crate) fn peek(&self, date: NaiveDate) -> Option<(Arc<Billing>, Overlay)> {
        if env::var("SEMON_NO_MAGPIE").as_deref() == Ok("1") {
            return None;
        }
        let state = self.0.lock().ok()?;
        let entry = state.entry.as_ref().filter(|entry| entry.date == date)?;
        Some((Arc::clone(&entry.billing), entry.overlay))
    }

    pub(crate) fn get(&self, date: NaiveDate) -> (Arc<Billing>, &'static str, Overlay) {
        self.get_with(date, move |previous| {
            ClientConfig::from_env().map(|client| client.fetch(date, previous))
        })
    }

    /// Receiver reads may initiate a refresh even on a cold cache. All
    /// credential reads and gateway requests happen on the refresh thread.
    pub(crate) fn get_nonblocking(&self, date: NaiveDate) -> (Arc<Billing>, &'static str, Overlay) {
        if env::var("SEMON_NO_MAGPIE").as_deref() == Ok("1") {
            return (
                Arc::default(),
                "unconfigured",
                Overlay::Absent("unconfigured"),
            );
        }
        self.get_nonblocking_with(date, move |previous| {
            ClientConfig::from_env().map(|client| client.fetch(date, previous))
        })
    }

    fn get_nonblocking_with(
        &self,
        date: NaiveDate,
        fetch: impl FnOnce(Option<&Billing>) -> Option<(Billing, bool)> + Send + 'static,
    ) -> (Arc<Billing>, &'static str, Overlay) {
        let Ok(mut state) = self.0.try_lock() else {
            return (Arc::default(), "refreshing", Overlay::Absent("refreshing"));
        };
        let current = state.entry.as_ref().filter(|entry| entry.date == date);
        if let Some(entry) = current
            && !state.refreshing
            && entry.completed.elapsed() < TTL
        {
            return (Arc::clone(&entry.billing), "cache", entry.overlay);
        }
        let incremental = current.is_some();
        let billing = current.map_or_else(Arc::default, |entry| Arc::clone(&entry.billing));
        let unconfigured = Overlay::Absent("unconfigured");
        let overlay = if current.is_some_and(|entry| entry.overlay == unconfigured) {
            unconfigured
        } else {
            Overlay::Absent("refreshing")
        };
        if !state.refreshing {
            if !incremental {
                state.entry = Some(CacheEntry::new(date, Arc::clone(&billing), overlay));
            }
            state.refreshing = true;
            drop(state);
            self.spawn_refresh(date, &billing, incremental, fetch);
        }
        (billing, "refreshing", overlay)
    }

    fn get_with(
        &self,
        date: NaiveDate,
        fetch: impl FnOnce(Option<&Billing>) -> Option<(Billing, bool)> + Send + 'static,
    ) -> (Arc<Billing>, &'static str, Overlay) {
        let Ok(mut state) = self.0.lock() else {
            return (
                Arc::default(),
                "unavailable",
                Overlay::Absent("unavailable"),
            );
        };
        let Some(entry) = state.entry.as_ref().filter(|entry| entry.date == date) else {
            let (billing, source, overlay) = match fetch(None) {
                Some((billing, complete)) => (billing, "live", Overlay::fetched(complete)),
                None => (
                    Billing::default(),
                    "unconfigured",
                    Overlay::Absent("unconfigured"),
                ),
            };
            let billing = Arc::new(billing);
            state.entry = Some(CacheEntry::new(date, Arc::clone(&billing), overlay));
            return (billing, source, overlay);
        };
        let billing = Arc::clone(&entry.billing);
        let expired = entry.completed.elapsed() >= TTL;
        let unconfigured = entry.overlay == Overlay::Absent("unconfigured");
        let overlay = if (expired || state.refreshing) && !unconfigured {
            Overlay::Absent("refreshing")
        } else {
            entry.overlay
        };
        if expired && !state.refreshing {
            state.refreshing = true;
            drop(state);
            self.spawn_refresh(date, &billing, true, fetch);
        }
        (billing, "cache", overlay)
    }

    fn spawn_refresh(
        &self,
        date: NaiveDate,
        billing: &Arc<Billing>,
        incremental: bool,
        fetch: impl FnOnce(Option<&Billing>) -> Option<(Billing, bool)> + Send + 'static,
    ) {
        let refresh = Refresh {
            state: Arc::clone(&self.0),
            date,
            previous: Arc::clone(billing),
        };
        let _ = thread::Builder::new().spawn(move || {
            let previous = incremental.then_some(refresh.previous.as_ref());
            let (updated, overlay) = match fetch(previous) {
                Some((billing, complete)) => (billing, Overlay::fetched(complete)),
                None => (Billing::default(), Overlay::Absent("unconfigured")),
            };
            if let Ok(mut state) = refresh.state.lock()
                && let Some(entry) = state.entry.as_mut().filter(|entry| {
                    entry.date == refresh.date && Arc::ptr_eq(&entry.billing, &refresh.previous)
                })
            {
                entry.overlay = overlay;
                if updated != *refresh.previous {
                    entry.billing = Arc::new(updated);
                    entry.completed = Instant::now();
                }
            }
            drop(refresh);
        });
    }
}

#[derive(Default, PartialEq)]
pub(crate) struct Billing {
    pub today: Option<Vec<Call>>,
    pub openrouter_week: Option<OpenRouterWeek>,
    pub quota: Vec<Value>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub(crate) struct OpenRouterWeek {
    pub daily: f64,
    pub observed: bool,
}

#[derive(Clone, Debug, PartialEq)]
pub(crate) struct Call {
    pub provider: String,
    pub access: &'static str,
    pub harness: Option<&'static str>,
    pub native_session: Option<String>,
    pub session: Option<String>,
    pub response: Option<String>,
    stamp: DateTime<Utc>,
    cost: Option<f64>,
}

impl Call {
    pub(crate) fn parse(row: &Value) -> Option<Self> {
        let string = |field| {
            row[field]
                .as_str()
                .filter(|s| !s.trim().is_empty() && s.len() <= 512)
        };
        let provider = string("provider")
            .filter(|p| {
                matches!(
                    *p,
                    "codex"
                        | "copilot"
                        | "kiro"
                        | "openrouter"
                        | "grok"
                        | "anthropic"
                        | "openai"
                        | "claude"
                        | "typesafe"
                )
            })
            .unwrap_or("unknown");
        let response = string("response_id");
        let harness = match string("agent") {
            Some("codex") => Some("codex"),
            Some("claude") => Some("claude"),
            _ if response.is_some_and(|id| id.starts_with("resp_")) => Some("codex"),
            _ if response.is_some_and(|id| id.starts_with("msg_")) => Some("claude"),
            _ => match provider {
                "codex" | "openai" => Some("codex"),
                "anthropic" | "claude" | "kiro" => Some("claude"),
                _ => None,
            },
        };
        Some(Self {
            provider: provider.to_owned(),
            access: match string("access") {
                Some("api") => "api",
                Some("subscription") => "subscription",
                _ => "unknown",
            },
            harness,
            native_session: string("native_session").map(str::to_owned),
            session: string("session").map(str::to_owned),
            response: response.map(str::to_owned),
            stamp: timestamp(&row["t"])?,
            cost: number(&row["cost"]),
        })
    }

    pub(crate) fn is_harness(&self) -> bool {
        self.provider != "typesafe"
            && (matches!(
                self.provider.as_str(),
                "codex" | "copilot" | "kiro" | "openrouter" | "grok"
            ) || self.harness.is_some()
                || (self.native_session.is_some() && self.response.is_some()))
    }
}

pub(crate) fn number(value: &Value) -> Option<f64> {
    value
        .as_f64()
        .filter(|v| v.is_finite() && *v >= 0.0)
        .map(|v| if v == 0.0 { 0.0 } else { v })
}

fn timestamp(value: &Value) -> Option<DateTime<Utc>> {
    let value = value.as_str()?;
    DateTime::parse_from_rfc3339(value)
        .ok()
        .map(|dt| dt.to_utc())
}

struct ClientConfig {
    http: Client,
    usage: Url,
    quotas: Option<Url>,
    header: (HeaderName, HeaderValue),
}

fn endpoint(raw: &str) -> Option<Url> {
    let url = Url::parse(raw).ok()?;
    let https = url.scheme() == "https";
    let allow_test_http = cfg!(test)
        || (cfg!(debug_assertions) && env::var("SEMON_MAGPIE_TEST_HTTP").as_deref() == Ok("1"));
    let test_http =
        allow_test_http && url.scheme() == "http" && url.host_str() == Some("127.0.0.1");
    ((https || test_http)
        && url.has_host()
        && url.username().is_empty()
        && url.password().is_none()
        && url.query().is_none()
        && url.fragment().is_none())
    .then_some(url)
}

impl ClientConfig {
    fn from_env() -> Option<Self> {
        if env::var("SEMON_NO_MAGPIE").as_deref() == Ok("1") {
            return None;
        }
        let usage = endpoint(&env::var("SEMON_MAGPIE_URL").unwrap_or_else(|_| USAGE_URL.into()))?;
        // A different usage origin must have an independently configured credential.
        let header_path = env::var_os("SEMON_MAGPIE_HEADER_FILE")
            .map(PathBuf::from)
            .or_else(|| {
                if usage.origin() != endpoint(USAGE_URL)?.origin() {
                    return None;
                }
                crate::analytics_api::env_path("HOME")
                    .map(|home| home.join(".config/magpie/semon-read.hdr"))
            })?;
        let header = crate::analytics_api::read_regular_file(&header_path, 8192).ok()?;
        let quotas = env::var("SEMON_MAGPIE_QUOTAS_URL").ok();
        Self::new(usage, quotas.as_deref(), std::str::from_utf8(&header).ok()?)
    }

    fn new(usage: Url, quotas: Option<&str>, header: &str) -> Option<Self> {
        let quotas = match quotas {
            Some(raw) => endpoint(raw).filter(|url| url.origin() == usage.origin()),
            None => {
                let mut quotas = usage.clone();
                quotas.set_path(QUOTAS_PATH);
                Some(quotas)
            }
        };
        let (name, value) = header.trim().split_once(':')?;
        let value = value.trim();
        if name.is_empty()
            || !name.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-')
            || value.is_empty()
            || !value.bytes().all(|b| (b' '..=b'~').contains(&b))
        {
            return None;
        }
        let name = HeaderName::from_bytes(name.as_bytes()).ok()?;
        let mut value = HeaderValue::from_str(value).ok()?;
        value.set_sensitive(true);
        let http = Client::builder()
            .no_proxy()
            .redirect(reqwest::redirect::Policy::none())
            .connect_timeout(Duration::from_secs(5))
            // Blocking reqwest applies this deadline through the body read.
            .timeout(Duration::from_secs(8))
            .build()
            .ok()?;
        Some(Self {
            http,
            usage,
            quotas,
            header: (name, value),
        })
    }

    fn get(&self, url: Url) -> Option<Value> {
        let reply = self
            .http
            .get(url)
            .header(&self.header.0, self.header.1.clone())
            .send()
            .ok()?;
        if !reply.status().is_success()
            || reply.content_length().is_some_and(|n| n > MAX_BODY as u64)
        {
            return None;
        }
        let mut body = Vec::new();
        reply
            .take((MAX_BODY + 1) as u64)
            .read_to_end(&mut body)
            .ok()?;
        if body.len() > MAX_BODY {
            return None;
        }
        serde_json::from_slice(&body).ok()
    }

    fn page(&self, today: NaiveDate, openrouter: bool, offset: usize) -> Option<Page> {
        let mut url = self.usage.clone();
        url.query_pairs_mut().extend_pairs([
            ("via", "through"),
            ("period", if openrouter { "30d" } else { "today" }),
            ("limit", &PAGE_SIZE.to_string()),
            ("offset", &offset.to_string()),
        ]);
        if openrouter {
            url.query_pairs_mut().append_pair("provider", "openrouter");
        }
        let reply = self.get(url)?;
        let total = usize::try_from(reply["total"].as_u64()?).ok()?;
        let raw = reply["rows"].as_array()?;
        if raw.len() > PAGE_SIZE || raw.len() > total.checked_sub(offset)? {
            return None;
        }
        let rows: Vec<_> = raw.iter().map(Call::parse).collect::<Option<_>>()?;
        if !openrouter && rows.iter().any(|row| row.stamp.date_naive() != today) {
            return None;
        }
        Some(Page { total, rows })
    }

    fn openrouter_pages(&self, today: NaiveDate) -> Option<Vec<Call>> {
        let first = self.page(today, true, 0)?;
        let mut rows = first.rows;
        for _ in 1..3 {
            if rows.len() == first.total {
                break;
            }
            let page = self.page(today, true, rows.len())?;
            if page.total != first.total || page.rows.is_empty() {
                return None;
            }
            rows.extend(page.rows);
        }
        (rows.len() == first.total).then_some(rows)
    }

    fn fetch_quotas(&self) -> Option<Vec<Value>> {
        let payload = self.get(self.quotas.clone()?)?;
        Some(quota_headroom(payload["data"].as_array()?))
    }

    fn fetch(&self, today: NaiveDate, previous: Option<&Billing>) -> (Billing, bool) {
        let start = today - Days::new(7);
        std::thread::scope(|scope| {
            let week = scope.spawn(|| {
                let rows = self.openrouter_pages(today)?;
                let mut observed = false;
                let total = rows
                    .iter()
                    .filter(|row| {
                        row.provider == "openrouter"
                            && row.access == "api"
                            && (start..today).contains(&row.stamp.date_naive())
                    })
                    .try_fold(0.0, |sum, row| {
                        observed = true;
                        Some(sum + row.cost?)
                    })?;
                total.is_finite().then_some(OpenRouterWeek {
                    daily: total / 7.0,
                    observed,
                })
            });
            let quotas = scope.spawn(|| self.fetch_quotas());
            let calls = today_pages(
                |offset| self.page(today, false, offset),
                previous.and_then(|billing| billing.today.as_deref()),
            );
            let week = week.join().unwrap_or_default();
            let quotas = quotas.join().unwrap_or_default();
            let complete = calls.is_some() && week.is_some() && quotas.is_some();
            let billing = Billing {
                today: calls.or_else(|| previous.and_then(|billing| billing.today.clone())),
                openrouter_week: week
                    .or_else(|| previous.and_then(|billing| billing.openrouter_week)),
                quota: quotas
                    .or_else(|| previous.map(|billing| billing.quota.clone()))
                    .unwrap_or_default(),
            };
            (billing, complete)
        })
    }
}

struct Page {
    total: usize,
    rows: Vec<Call>,
}

impl Page {
    fn aligned(self, offset: usize, first_total: usize) -> Option<(usize, Vec<Call>)> {
        // The daily feed prepends new rows. Translate the offset back to the
        // first page's snapshot using the total returned with these rows.
        let shift = self.total.checked_sub(first_total)?;
        let start = offset.saturating_sub(shift);
        let skip = shift.saturating_sub(offset).min(self.rows.len());
        Some((start, self.rows.into_iter().skip(skip).collect()))
    }
}

fn merge_page(collected: &mut Vec<Call>, start: usize, rows: Vec<Call>) -> Option<()> {
    let overlap = collected.get(start..)?.len().min(rows.len());
    // Use feed position plus the parsed call (including its full timestamp).
    // Keep distinct occurrences even when their accounting fields match.
    if collected[start..start + overlap] != rows[..overlap] {
        return None;
    }
    collected.extend(rows.into_iter().skip(overlap));
    Some(())
}

fn incremental_today(
    fetch: &impl Fn(usize) -> Option<Page>,
    first: &Page,
    previous: &[Call],
) -> Option<Vec<Call>> {
    if previous.is_empty() {
        return None;
    }
    let anchor = first.total.checked_sub(previous.len())?;
    if anchor >= REFRESH_PAGES * PAGE_SIZE {
        return None;
    }
    let mut rows = first.rows.clone();
    let mut shift = 0;
    for _ in 1..REFRESH_PAGES {
        if rows.len() > anchor {
            break;
        }
        let offset = rows.len() + shift;
        let page = fetch(offset)?;
        shift = page.total.checked_sub(first.total)?;
        let (start, page) = page.aligned(offset, first.total)?;
        merge_page(&mut rows, start, page)?;
    }
    // The total locates the old head even if distinct calls share a key.
    // Compare all overlap already fetched before trusting the cached tail.
    let overlap = rows.get(anchor..)?;
    if overlap.is_empty() || !previous.starts_with(overlap) {
        return None;
    }
    rows.truncate(anchor);
    rows.extend_from_slice(previous);
    Some(rows)
}

fn today_pages(
    fetch: impl Fn(usize) -> Option<Page> + Sync,
    previous: Option<&[Call]>,
) -> Option<Vec<Call>> {
    let first = fetch(0)?;
    if first.rows.len() == first.total {
        return Some(first.rows);
    }
    if first.rows.is_empty() || first.total > TODAY_PAGES * PAGE_SIZE {
        return None;
    }
    if let Some(rows) = previous.and_then(|rows| incremental_today(&fetch, &first, rows)) {
        return Some(rows);
    }

    let total = first.total;
    let mut rows = first.rows;
    let offsets = (rows.len()..total).step_by(PAGE_SIZE).collect::<Vec<_>>();
    let aborted = AtomicBool::new(false);
    let (mut pages, mut latest_total) = thread::scope(|scope| {
        let workers: Vec<_> = (0..PAGE_WORKERS.min(offsets.len()))
            .map(|worker| {
                let fetch = &fetch;
                let offsets = &offsets;
                let aborted = &aborted;
                scope.spawn(move || {
                    offsets
                        .iter()
                        .copied()
                        .skip(worker)
                        .step_by(PAGE_WORKERS)
                        .map(|offset| {
                            if aborted.load(Ordering::Relaxed) {
                                return None;
                            }
                            let Some(page) = fetch(offset) else {
                                aborted.store(true, Ordering::Relaxed);
                                return None;
                            };
                            Some((offset, page))
                        })
                        .collect::<Option<Vec<_>>>()
                })
            })
            .collect();
        let mut pages = Vec::with_capacity(offsets.len());
        let mut latest_total = total;
        for worker in workers {
            for (offset, page) in worker.join().ok()?? {
                latest_total = latest_total.max(page.total);
                pages.push(page.aligned(offset, total)?);
            }
        }
        Some((pages, latest_total))
    })?;
    pages.sort_by_key(|(start, _)| *start);
    let mut remaining = TODAY_PAGES.checked_sub(1 + offsets.len())?;
    let mut fill_gap = |rows: &mut Vec<Call>, end| {
        while rows.len() < end {
            remaining = remaining.checked_sub(1)?;
            let offset = latest_total - total + rows.len();
            let page = fetch(offset)?;
            if page.total < latest_total || page.rows.is_empty() {
                return None;
            }
            latest_total = page.total;
            let (start, page) = page.aligned(offset, total)?;
            merge_page(rows, start, page)?;
        }
        Some(())
    };
    for (start, page) in pages {
        fill_gap(&mut rows, start)?;
        merge_page(&mut rows, start, page)?;
    }
    // Moving offsets (or short pages) can leave gaps between the parallel
    // responses and after the final response. Read only the missing ranges.
    fill_gap(&mut rows, total)?;
    (rows.len() == total).then_some(rows)
}

fn quota_headroom(accounts: &[Value]) -> Vec<Value> {
    const PROVIDERS: [(&str, &str, &str); 4] = [
        ("copilot", "Copilot", "Premium requests"),
        ("kiro", "Kiro", "Credits"),
        ("codex", "Codex", "7 days"),
        ("grok", "Grok", "7 days"),
    ];
    let mut selected = BTreeMap::new();
    for account in accounts {
        let Some((provider, label, preferred)) =
            PROVIDERS.iter().copied().find(|(provider, _, _)| {
                account["provider"] == *provider && account["kind"] == "subscription"
            })
        else {
            continue;
        };
        for window in account["windows"].as_array().into_iter().flatten() {
            if window["unlimited"] == true || window["text"] == true || window["lane"] == "images" {
                continue;
            }
            let primary = window["name"] == preferred;
            if selected
                .get(provider)
                .is_some_and(|(is_primary, _)| *is_primary || !primary)
            {
                continue;
            }
            let used = number(&window["used"]);
            let remaining = number(&window["remaining"]);
            let amount = number(&window["amount"]);
            let limit = number(&window["limit"]);
            let credits = window["unit"]
                .as_str()
                .is_some_and(|unit| unit.trim().eq_ignore_ascii_case("credits"));
            let mut summary = match (amount.zip(limit).filter(|_| credits), used, remaining) {
                (Some((amount, limit)), used, _) => {
                    let mut label =
                        format!("{} / {} credits used", compact(amount), compact(limit));
                    if let Some(used) = used {
                        label.push_str(&format!(" ({used:.1}%)"));
                    }
                    label
                }
                (_, Some(used), Some(remaining)) => {
                    format!("{used:.1}% used ({remaining:.1}% remaining)")
                }
                (_, Some(used), None) => format!("{used:.1}% used"),
                (_, None, Some(remaining)) => format!("{remaining:.1}% remaining"),
                _ => continue,
            };
            let reset = timestamp(&window["resetsAt"]);
            if let Some(reset) = reset {
                summary.push_str(&format!(" until {}", reset.date_naive()));
            }
            let mut sanitized = json!({
                "provider": provider, "label": label, "summary": summary,
                "used_pct": used, "remaining_pct": remaining,
                "reset_at_utc": reset.map(|dt| dt.to_rfc3339_opts(chrono::SecondsFormat::AutoSi, true)),
            });
            if credits {
                sanitized["credits_used"] = json!(amount);
                sanitized["credits_limit"] = json!(limit);
            }
            selected.insert(provider, (primary, sanitized));
        }
    }
    PROVIDERS
        .iter()
        .filter_map(|(provider, _, _)| selected.remove(provider).map(|(_, row)| row))
        .collect()
}

fn compact(value: f64) -> String {
    let rounded = format!("{value:.2}");
    rounded
        .trim_end_matches('0')
        .trim_end_matches('.')
        .to_owned()
}

#[cfg(test)]
mod tests {
    use std::{
        io::{BufRead, BufReader, Write},
        net::TcpListener,
        sync::{
            Barrier,
            atomic::{AtomicBool, AtomicUsize, Ordering},
        },
        thread,
    };

    use super::*;

    #[test]
    fn usage_and_quotas_use_bounded_queries_and_only_return_sanitized_fields() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let mock = thread::spawn(move || {
            for _ in 0..3 {
                let (mut conn, _) = server.accept().unwrap();
                let mut reader = BufReader::new(&conn);
                let mut path = String::new();
                reader.read_line(&mut path).unwrap();
                assert!(
                    reader
                        .lines()
                        .take_while(|line| line.as_deref().is_ok_and(|line| !line.is_empty()))
                        .any(|line| line
                            .as_deref()
                            .is_ok_and(|line| line
                                .eq_ignore_ascii_case("authorization: Bearer fixture-only")))
                );
                let body = if path.contains("/v1/magpie/quotas") {
                    json!({"data": [
                        {"provider":"copilot", "kind":"subscription", "user":"fixture@example.invalid", "accountId":"private-id",
                         "windows":[{"name":"Premium requests","used":-0.0,"remaining":100,"unit":"requests","amount":0,"limit":200}]},
                        {"provider":"kiro", "kind":"subscription", "windows":[
                            {"name":"Secondary", "remaining":81, "unit":"tokens", "amount":100, "limit":101},
                            {"name":"Credits", "used":20, "amount":5, "limit":25, "unit":"credits",
                             "resetsAt":"2026-12-08T08:00:00+08:00"}]},
                        {"provider":"unknown", "kind":"subscription", "windows":[{"used":35}]},
                    ]})
                } else if path.contains("period=30d") {
                    assert!(path.contains("provider=openrouter"));
                    let row = |t, provider, access, cost| json!({"t": t, "provider": provider, "access":access, "cost":cost});
                    json!({"total":5, "rows":[
                        row("2026-12-03T00:00:00Z","openrouter","api",100.0),
                        row("2026-11-26T00:00:00Z","openrouter","api",14.0),
                        row("2026-11-25T23:59:59Z","openrouter","api",80.0),
                        row("2026-12-01T00:00:00Z","typesafe","api",999.0),
                        row("2026-12-01T00:00:00Z","openrouter","subscription",999.0),
                    ]})
                } else {
                    assert!(path.contains("period=today"));
                    json!({"total":2, "rows":[
                        {"t":"2026-12-03T01:00:00Z","provider":"typesafe","access":"api","agent":"claude","cost":999.0},
                        {"t":"2026-12-03T00:30:00Z","provider":"kiro","access":"subscription","cost":999.0},
                    ]})
                }.to_string();
                write!(
                    conn,
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                    body.len()
                )
                .unwrap();
            }
        });
        let url = endpoint(&format!("http://{address}/usage")).unwrap();
        let config =
            ClientConfig::new(url.clone(), None, "Authorization: Bearer fixture-only").unwrap();
        let (report, complete) = config.fetch(NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(), None);
        assert!(complete);
        mock.join().unwrap();
        assert_eq!(
            report.openrouter_week,
            Some(OpenRouterWeek {
                daily: 2.0,
                observed: true
            })
        );
        assert_eq!(
            report
                .today
                .unwrap()
                .iter()
                .filter(|call| call.is_harness())
                .count(),
            1
        );
        assert_eq!(
            report.quota[0]["used_pct"].as_f64().unwrap().to_bits(),
            0.0f64.to_bits()
        );
        assert_eq!(report.quota[0]["remaining_pct"], 100.0);
        assert!(report.quota[0].get("credits_limit").is_none());
        assert_eq!(report.quota[1]["credits_used"], 5.0);
        assert_eq!(report.quota[1]["credits_limit"], 25.0);
        assert_eq!(report.quota[1]["reset_at_utc"], "2026-12-08T00:00:00Z");
        let serialized = json!(report.quota).to_string();
        for private in ["example.invalid", "private-id", "fixture-only"] {
            assert!(!serialized.contains(private));
        }

        let config = ClientConfig::new(
            url,
            Some("https://example.invalid/quotas"),
            "Authorization: fixture-only",
        )
        .unwrap();
        assert!(config.quotas.is_none());
        let (failed, complete) = config.fetch(NaiveDate::from_ymd_opt(2026, 12, 3).unwrap(), None);
        assert!(!complete);
        assert!(
            failed.today.is_none() && failed.openrouter_week.is_none() && failed.quota.is_empty()
        );
        assert!(endpoint("http://example.invalid/usage").is_none());
        assert!(endpoint("https://user@example.invalid/usage").is_none());
    }

    fn calls(count: usize, start: u64) -> Vec<Call> {
        (start..start + count as u64)
            .rev()
            .map(|id| {
                Call::parse(&json!({
                    "t": "2026-12-03T01:00:00Z",
                    "provider": "openrouter",
                    "response_id": format!("fixture-{id}"),
                    "cost": 0.125
                }))
                .unwrap()
            })
            .collect()
    }

    fn fixture_page(rows: &[Call], offset: usize) -> Page {
        Page {
            total: rows.len(),
            rows: rows.iter().skip(offset).take(PAGE_SIZE).cloned().collect(),
        }
    }

    #[test]
    fn parallel_today_pages_match_the_sequential_snapshot_during_prepends() {
        let mut original = calls(PAGE_SIZE * 5 + 49, 0);
        // Identical billable calls can straddle a page boundary.
        original[PAGE_SIZE] = original[PAGE_SIZE - 1].clone();
        let mut early = calls(2, 50_000);
        early.extend_from_slice(&original);
        let mut late = calls(5, 51_000);
        late.extend_from_slice(&early);
        let first_workers = Barrier::new(2);
        let first = AtomicBool::new(false);
        let second = AtomicBool::new(false);
        let merged = today_pages(
            |offset| {
                let feed = if offset == 0 {
                    &original
                } else if offset == PAGE_SIZE && !first.swap(true, Ordering::Relaxed) {
                    first_workers.wait();
                    &late
                } else if offset == PAGE_SIZE * 2 && !second.swap(true, Ordering::Relaxed) {
                    // One response sees an earlier total than neighboring
                    // responses, so the merge has both overlaps and gaps.
                    first_workers.wait();
                    &early
                } else {
                    &late
                };
                Some(fixture_page(feed, offset))
            },
            None,
        )
        .unwrap();
        let sequential: Vec<_> = (0..original.len())
            .step_by(PAGE_SIZE)
            .flat_map(|offset| fixture_page(&original, offset).rows)
            .collect();
        assert_eq!(merged, sequential);
    }

    #[test]
    fn same_day_refresh_reads_the_head_and_recovers_from_a_missing_anchor() {
        let old = calls(PAGE_SIZE * 2 + 10, 0);
        let mut current = calls(7, 20_000);
        current.extend_from_slice(&old);
        let count = AtomicUsize::new(0);
        let merged = today_pages(
            |offset| {
                count.fetch_add(1, Ordering::SeqCst);
                Some(fixture_page(&current, offset))
            },
            Some(&old),
        )
        .unwrap();
        assert_eq!(merged, current);
        assert_eq!(count.swap(0, Ordering::SeqCst), 1);

        let replaced = calls(current.len(), 40_000);
        let merged = today_pages(
            |offset| {
                count.fetch_add(1, Ordering::SeqCst);
                Some(fixture_page(&replaced, offset))
            },
            Some(&old),
        )
        .unwrap();
        assert_eq!(merged, replaced);
        assert_eq!(
            count.load(Ordering::SeqCst),
            replaced.len().div_ceil(PAGE_SIZE)
        );
    }

    #[test]
    fn incremental_today_finds_the_cached_head_after_two_new_pages() {
        let old = calls(PAGE_SIZE * 2 + 10, 0);
        let mut current = calls(2 * PAGE_SIZE, 20_000);
        current.extend_from_slice(&old);
        let mut prepended = calls(3, 30_000);
        prepended.extend_from_slice(&current);
        let count = AtomicUsize::new(0);
        let merged = today_pages(
            |offset| {
                let page = count.fetch_add(1, Ordering::SeqCst);
                assert_eq!(offset, [0, PAGE_SIZE, 2 * PAGE_SIZE][page]);
                Some(fixture_page(
                    if page == 0 { &current } else { &prepended },
                    offset,
                ))
            },
            Some(&old),
        )
        .unwrap();
        assert_eq!(merged, current);
        assert_eq!(count.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn cold_callers_share_failed_lookups_and_a_new_day_fetches_synchronously() {
        let cache = Cache::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let count = Arc::new(AtomicUsize::new(0));
        let barrier = Barrier::new(6);
        thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    barrier.wait();
                    let count = Arc::clone(&count);
                    let (report, source, _) = cache.get_with(day, move |previous| {
                        assert!(previous.is_none());
                        count.fetch_add(1, Ordering::SeqCst);
                        Some((Billing::default(), true))
                    });
                    assert!(report.today.is_none());
                    assert!(matches!(source, "live" | "cache"));
                });
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);

        let next_day = day.succ_opt().unwrap();
        let (next, source, _) = cache.get_with(next_day, |previous| {
            assert!(previous.is_none());
            Some((
                Billing {
                    today: Some(Vec::new()),
                    ..Billing::default()
                },
                true,
            ))
        });
        assert_eq!(next.today.as_deref(), Some(&[][..]));
        assert_eq!(source, "live");
    }

    #[test]
    fn overlay_metadata_distinguishes_absent_degraded_and_complete_samples() {
        let cache = Cache::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let (_, _, unconfigured) = cache.get_with(day, |_| None);
        let (_, _, cached) = cache.get_with(day, |_| panic!("fresh unconfigured entry"));
        assert_eq!(unconfigured, cached);
        let next_day = day.succ_opt().unwrap();
        let (_, _, unavailable) = cache.get_with(next_day, |_| Some((Billing::default(), false)));
        let third_day = next_day.succ_opt().unwrap();
        let (_, _, applied) = cache.get_with(third_day, |_| Some((Billing::default(), true)));
        let (_, _, cached_applied) = cache.get_with(third_day, |_| panic!("fresh applied sample"));
        let mut report = json!({});
        for (overlay, reason) in [(unconfigured, "unconfigured"), (unavailable, "unavailable")] {
            overlay.apply(&mut report);
            assert!(report["overlay_as_of"].is_null());
            assert_eq!(report["overlay_reason"], reason);
        }
        applied.apply(&mut report);
        assert!(report["overlay_as_of"].as_str().unwrap().ends_with('Z'));
        assert!(report["overlay_reason"].is_null());
        assert_eq!(applied, cached_applied);
    }

    #[test]
    fn expired_nonblocking_entry_keeps_the_unconfigured_overlay_during_refresh() {
        let cache = Cache::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let (_, _, unconfigured) = cache.get_with(day, |_| None);
        cache.0.lock().unwrap().entry.as_mut().unwrap().completed = Instant::now() - TTL;
        let (finish_tx, finish_rx) = std::sync::mpsc::channel();

        let (_, _, overlay) = cache.get_nonblocking_with(day, move |_| {
            let _ = finish_rx.recv();
            None
        });
        assert_eq!(overlay, unconfigured);
        let (_, _, overlay) = cache.get_nonblocking_with(day, |_| panic!("duplicate refresh"));
        assert_eq!(overlay, unconfigured);
        finish_tx.send(()).unwrap();
    }

    #[test]
    fn expired_warm_callers_share_the_previous_billing_during_one_refresh() {
        use std::sync::mpsc;

        let cache = Cache::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let (old, source, _) = cache.get_with(day, |_| None);
        assert_eq!(source, "unconfigured");
        cache.0.lock().unwrap().entry.as_mut().unwrap().completed = Instant::now() - TTL;

        let (started_tx, started_rx) = mpsc::channel();
        let (finish_tx, finish_rx) = mpsc::channel();
        let (stale_tx, stale_rx) = mpsc::channel();
        thread::scope(|scope| {
            scope.spawn(|| {
                let (stale, source, overlay) = cache.get_with(day, move |previous| {
                    assert!(previous.is_some());
                    started_tx.send(()).unwrap();
                    finish_rx.recv().unwrap();
                    Some((
                        Billing {
                            today: Some(calls(1, 0)),
                            ..Billing::default()
                        },
                        true,
                    ))
                });
                assert_eq!(source, "cache");
                assert_eq!(overlay, Overlay::Absent("unconfigured"));
                stale_tx.send(stale).unwrap();
            });
            let deadline = Duration::from_secs(2);
            let started = started_rx.recv_timeout(deadline);
            let stale = stale_rx.recv_timeout(deadline);
            let checks = if let Ok(stale) = &stale {
                assert!(Arc::ptr_eq(&old, stale));
                (0..6)
                    .map(|_| scope.spawn(|| cache.get_with(day, |_| panic!("duplicate refresh"))))
                    .collect::<Vec<_>>()
            } else {
                Vec::new()
            };
            for check in checks {
                let (cached, source, _) = check.join().unwrap();
                assert!(Arc::ptr_eq(&old, &cached));
                assert_eq!(source, "cache");
            }
            finish_tx.send(()).unwrap();
            started.unwrap();
            stale.unwrap();
        });
        let updated = wait_for_refresh(&cache);
        assert_eq!(updated.today.as_ref().unwrap().len(), 1);
        assert!(!Arc::ptr_eq(&old, &updated));
    }

    #[test]
    fn failed_and_partial_warm_refreshes_preserve_good_billing_and_back_off() {
        let server = TcpListener::bind("127.0.0.1:0").unwrap();
        let address = server.local_addr().unwrap();
        let mock = thread::spawn(move || {
            for quota_body in ["{\"data\":null}", "{\"data\":[]}"] {
                for _ in 0..3 {
                    let (mut conn, _) = server.accept().unwrap();
                    let mut reader = BufReader::new(&conn);
                    let mut path = String::new();
                    reader.read_line(&mut path).unwrap();
                    for header in reader.lines() {
                        if header.unwrap().is_empty() {
                            break;
                        }
                    }
                    let (status, body) = if path.contains(QUOTAS_PATH) {
                        ("200 OK", quota_body)
                    } else if path.contains("period=30d") {
                        ("200 OK", r#"{"total":1,"rows":[{}]}"#)
                    } else {
                        ("503 Service Unavailable", "")
                    };
                    write!(
                        conn,
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                        body.len()
                    )
                    .unwrap();
                }
            }
        });
        let cache = Cache::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let (old, _, _) = cache.get_with(day, |_| {
            Some((
                Billing {
                    today: Some(calls(1, 0)),
                    openrouter_week: Some(OpenRouterWeek {
                        daily: 2.0,
                        observed: true,
                    }),
                    quota: vec![json!({"provider": "codex", "remaining_pct": 50.0})],
                },
                true,
            ))
        });

        for empty_quota in [false, true] {
            cache.0.lock().unwrap().entry.as_mut().unwrap().completed = Instant::now() - TTL;
            let url = endpoint(&format!("http://{address}/usage")).unwrap();
            let client = ClientConfig::new(url, None, "Authorization: fixture-only").unwrap();
            let (stale, _, _) =
                cache.get_with(day, move |previous| Some(client.fetch(day, previous)));
            assert!(Arc::ptr_eq(&old, &stale));

            let refreshed = wait_for_refresh(&cache);
            assert!(refreshed.today == old.today);
            assert_eq!(refreshed.openrouter_week, old.openrouter_week);
            if empty_quota {
                assert!(refreshed.quota.is_empty());
            } else {
                assert_eq!(refreshed.quota, old.quota);
                assert!(Arc::ptr_eq(&old, &refreshed));
            }
            assert!(Arc::ptr_eq(
                &refreshed,
                &cache.get_with(day, |_| panic!("refresh before TTL")).0
            ));
            assert!(!cache.0.lock().unwrap().refreshing);
        }
        mock.join().unwrap();
    }

    #[test]
    fn panicking_warm_refresh_renews_the_previous_entry() {
        let cache = Cache::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let (old, _, _) = cache.get_with(day, |_| None);
        cache.0.lock().unwrap().entry.as_mut().unwrap().completed = Instant::now() - TTL;
        cache.get_with(day, |_| panic!("background refresh"));
        assert!(Arc::ptr_eq(&old, &wait_for_refresh(&cache)));
    }

    fn wait_for_refresh(cache: &Cache) -> Arc<Billing> {
        let deadline = Instant::now() + Duration::from_secs(5);
        loop {
            let state = cache.0.lock().unwrap();
            if !state.refreshing {
                let entry = state.entry.as_ref().unwrap();
                assert!(entry.completed.elapsed() < TTL);
                return Arc::clone(&entry.billing);
            }
            assert!(Instant::now() < deadline);
            drop(state);
            thread::yield_now();
        }
    }
}
