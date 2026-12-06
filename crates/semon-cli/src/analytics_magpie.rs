//! Read-only Magpie billing metadata. The public response uses allowlisted
//! fields and never includes gateway identities or the credential header.
use std::{
    collections::BTreeMap,
    env,
    io::Read,
    path::PathBuf,
    sync::{Arc, Mutex},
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

#[derive(Default)]
pub(crate) struct Cache(Mutex<Option<(NaiveDate, Instant, Arc<Billing>)>>);

impl Cache {
    pub(crate) fn get(&self, date: NaiveDate) -> Arc<Billing> {
        self.get_with(date, || {
            ClientConfig::from_env().map_or_else(Billing::default, |client| client.fetch(date))
        })
    }

    fn get_with(&self, date: NaiveDate, fetch: impl FnOnce() -> Billing) -> Arc<Billing> {
        // This lock only protects Magpie. It coalesces cold lookups and also
        // caches failed lookups so callers can keep using ASI during outages.
        let Ok(mut cache) = self.0.lock() else {
            return Arc::default();
        };
        if let Some((cached_date, completed, billing)) = cache.as_ref()
            && *cached_date == date
            && completed.elapsed() < TTL
        {
            return Arc::clone(billing);
        }
        let billing = Arc::new(fetch());
        *cache = Some((date, Instant::now(), Arc::clone(&billing)));
        billing
    }
}

#[derive(Default)]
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
    date: NaiveDate,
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
            date: timestamp(&row["t"])?.date_naive(),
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

    fn pages(&self, today: NaiveDate, openrouter: bool) -> Option<Vec<Call>> {
        let mut collected = Vec::new();
        let mut first_total = None;
        let mut previous_total = 0;
        let mut offset = 0;
        for _ in 0..if openrouter { 3 } else { 100 } {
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
            if raw.len() > PAGE_SIZE
                || offset + raw.len() > total
                || total < previous_total
                || (openrouter && first_total.is_some_and(|first| total != first))
            {
                return None;
            }
            let first = *first_total.get_or_insert(total);
            previous_total = total;
            let rows: Vec<_> = raw.iter().map(Call::parse).collect::<Option<_>>()?;
            if !openrouter && rows.iter().any(|row| row.date != today) {
                return None;
            }
            // New rows prepend to the daily feed. Confirm the overlap before
            // consuming rows, so moving offsets cannot silently double-count.
            let shift = total - first;
            let end = shift + collected.len();
            let overlap = offset.max(shift)..(offset + rows.len()).min(end);
            if overlap
                .into_iter()
                .any(|i| rows[i - offset] != collected[i - shift])
            {
                return None;
            }
            collected.extend(rows.into_iter().skip(end.saturating_sub(offset)));
            if collected.len() == first {
                return Some(collected);
            }
            let next = shift + collected.len();
            if raw.is_empty() || next <= offset {
                return None;
            }
            offset = next;
        }
        None
    }

    fn fetch(&self, today: NaiveDate) -> Billing {
        let start = today - Days::new(7);
        std::thread::scope(|scope| {
            let week = scope.spawn(|| {
                let rows = self.pages(today, true)?;
                let mut observed = false;
                let total = rows
                    .iter()
                    .filter(|row| {
                        row.provider == "openrouter"
                            && row.access == "api"
                            && (start..today).contains(&row.date)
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
            let quotas = scope.spawn(|| {
                self.quotas
                    .clone()
                    .and_then(|url| self.get(url))
                    .map(|payload| quota_headroom(&payload))
                    .unwrap_or_default()
            });
            Billing {
                today: self.pages(today, false),
                openrouter_week: week.join().unwrap_or_default(),
                quota: quotas.join().unwrap_or_default(),
            }
        })
    }
}

fn quota_headroom(payload: &Value) -> Vec<Value> {
    const PROVIDERS: [(&str, &str, &str); 4] = [
        ("copilot", "Copilot", "Premium requests"),
        ("kiro", "Kiro", "Credits"),
        ("codex", "Codex", "7 days"),
        ("grok", "Grok", "7 days"),
    ];
    let mut selected = BTreeMap::new();
    for account in payload["data"].as_array().into_iter().flatten() {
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
            atomic::{AtomicUsize, Ordering},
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
        let report = config.fetch(NaiveDate::from_ymd_opt(2026, 12, 3).unwrap());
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
        let failed = config.fetch(NaiveDate::from_ymd_opt(2026, 12, 3).unwrap());
        assert!(
            failed.today.is_none() && failed.openrouter_week.is_none() && failed.quota.is_empty()
        );
        assert!(endpoint("http://example.invalid/usage").is_none());
        assert!(endpoint("https://user@example.invalid/usage").is_none());
    }

    #[test]
    fn cold_callers_and_failures_share_the_ttl_lookup() {
        let cache = Cache::default();
        let day = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let count = AtomicUsize::new(0);
        let barrier = Barrier::new(6);
        thread::scope(|scope| {
            for _ in 0..6 {
                scope.spawn(|| {
                    barrier.wait();
                    let report = cache.get_with(day, || {
                        count.fetch_add(1, Ordering::SeqCst);
                        Billing::default()
                    });
                    assert!(report.today.is_none());
                });
            }
        });
        assert_eq!(count.load(Ordering::SeqCst), 1);
        let mut storage = cache.0.lock().unwrap();
        storage.as_mut().unwrap().1 = Instant::now() - TTL;
        drop(storage);
        cache.get_with(day, || {
            count.fetch_add(1, Ordering::SeqCst);
            Billing::default()
        });
        assert_eq!(count.load(Ordering::SeqCst), 2);
    }
}
