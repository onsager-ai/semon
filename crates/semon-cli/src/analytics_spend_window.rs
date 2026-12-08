//! Calendar windows and their UTC intervals. DuckDB timestamps in ASI are UTC.
use std::{collections::BTreeMap, path::Path, process::Command};

use chrono::{DateTime, Datelike, Days, FixedOffset, NaiveDate, NaiveDateTime, SecondsFormat, Utc};
use serde::Serialize;
use serde_json::Value;

pub(crate) const DAY_MS: i64 = 86_400_000;
pub(crate) const HOUR_MS: i64 = 3_600_000;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Granularity {
    Hour,
    Day,
}

impl Granularity {
    fn label(self) -> &'static str {
        match self {
            Self::Hour => "hour",
            Self::Day => "day",
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct Window {
    pub range: Option<&'static str>,
    pub from: NaiveDate,
    pub to: NaiveDate,
    granularity: Granularity,
    pub tz: String,
    pub buckets: Vec<Bucket>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize)]
pub(crate) struct Bucket {
    pub period: &'static str,
    pub label: String,
    pub start: i64,
    pub end: i64,
}

#[derive(Clone, Copy)]
struct Segment {
    start: i64,
    end: i64,
    offset: FixedOffset,
}

fn date(raw: &str) -> Result<NaiveDate, &'static str> {
    NaiveDate::parse_from_str(raw, "%Y-%m-%d")
        .ok()
        .filter(|date| raw.len() == 10 && date.to_string() == raw && date.year() > 0)
        .ok_or("expected a date in YYYY-MM-DD format")
}

fn offset(raw: &str) -> Option<FixedOffset> {
    let (&sign, digits) = raw.as_bytes().split_first()?;
    let sign = match sign {
        b'+' => 1,
        b'-' => -1,
        _ => return None,
    };
    let number = |pair: &[u8]| -> Option<i32> {
        let [a, b] = *pair else { return None };
        (a.is_ascii_digit() && b.is_ascii_digit()).then(|| i32::from((a - b'0') * 10 + (b - b'0')))
    };
    let hours = number(digits.get(..2)?)?;
    let minutes = digits.get(3..5).map(number).unwrap_or(Some(0))?;
    let seconds = digits.get(6..8).map(number).unwrap_or(Some(0))?;
    if !matches!(digits.len(), 2 | 5 | 8)
        || digits.get(2).is_some_and(|b| *b != b':')
        || digits.get(5).is_some_and(|b| *b != b':')
        || hours > 23
        || minutes > 59
        || seconds > 59
    {
        return None;
    }
    FixedOffset::east_opt(sign * (hours * 3600 + minutes * 60 + seconds))
}

fn midnight(date: NaiveDate) -> i64 {
    date.and_hms_opt(0, 0, 0)
        .expect("midnight")
        .and_utc()
        .timestamp_millis()
}

pub(crate) fn timestamp(ms: i64) -> Option<String> {
    Some(utc(ms)?.to_rfc3339_opts(SecondsFormat::Millis, true))
}

fn utc(ms: i64) -> Option<DateTime<Utc>> {
    DateTime::from_timestamp_millis(ms)
}

fn segments(tz: &str, first: i32, last: i32) -> Option<Vec<Segment>> {
    let fixed = match tz {
        "UTC" => FixedOffset::east_opt(0),
        raw if raw.len() == 6 => offset(raw),
        _ => None,
    };
    if let Some(offset) = fixed {
        return Some(vec![Segment {
            start: i64::MIN,
            end: i64::MAX,
            offset,
        }]);
    }

    let mut parts = tz.split('/');
    let first_part = parts.next()?;
    let valid = !first_part.is_empty()
        && first_part
            .bytes()
            .all(|b| b.is_ascii_alphabetic() || b == b'_')
        && parts.clone().count() <= 2
        && parts.all(|part| {
            !part.is_empty()
                && part
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b"_+-".contains(&b))
        });
    let zone = Path::new("/usr/share/zoneinfo").join(tz);
    if !valid || tz.len() > 128 || !zone.is_file() {
        return None;
    }
    // Use the host IANA database, including its rules after the last recorded
    // transition. ICU is not linked into the bundled DuckDB.
    let output = Command::new("zdump")
        .args(["-i", "-c", &format!("{first},{last}"), "--"])
        .arg(zone)
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let data = std::str::from_utf8(&output.stdout).ok()?;
    let mut result: Vec<Segment> = Vec::new();
    for line in data.lines().filter(|line| line.contains('\t')) {
        let mut fields = line.split('\t');
        let (day, time, value) = (fields.next()?, fields.next()?, fields.next()?);
        let offset = offset(value)?;
        let start = if day == "-" {
            i64::MIN
        } else {
            let time = match time.len() {
                2 => format!("{time}:00:00"),
                5 => format!("{time}:00"),
                _ => time.to_owned(),
            };
            NaiveDateTime::parse_from_str(&format!("{day}T{time}"), "%Y-%m-%dT%H:%M:%S")
                .ok()?
                .and_local_timezone(offset)
                .single()?
                .timestamp_millis()
        };
        if let Some(last) = result.last_mut() {
            last.end = start;
        }
        result.push(Segment {
            start,
            end: i64::MAX,
            offset,
        });
    }
    (!result.is_empty()).then_some(result)
}

impl Window {
    pub(crate) fn parse(params: &BTreeMap<String, String>, now: i64) -> Result<Self, Value> {
        Self::resolve(params, now).map_err(|detail| {
            crate::asi_error("invalid_argument", "Invalid spend arguments", detail)
        })
    }

    pub(crate) fn clamp_today_prior(&mut self, as_of: i64) {
        if self.range != Some("today") {
            return;
        }
        let Some(current_start) = self
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "current")
            .map(|bucket| bucket.start)
            .min()
        else {
            return;
        };
        let Some(prior_start) = self
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "prior")
            .map(|bucket| bucket.start)
            .min()
        else {
            return;
        };
        let prior_day_end = self
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "prior")
            .map(|bucket| bucket.end)
            .max()
            .expect("prior start exists");
        let elapsed = as_of.saturating_sub(current_start).max(0);
        let prior_cutoff = prior_start.saturating_add(elapsed).min(prior_day_end);
        for bucket in &mut self.buckets {
            if bucket.period == "prior" {
                bucket.end = bucket.end.min(prior_cutoff);
            }
        }
        self.buckets
            .retain(|bucket| bucket.period != "prior" || bucket.start < bucket.end);
    }

    fn resolve(params: &BTreeMap<String, String>, now: i64) -> Result<Self, &'static str> {
        if params.keys().any(|key| {
            !matches!(
                key.as_str(),
                "range" | "date" | "from" | "to" | "granularity" | "tz"
            )
        }) {
            return Err("unknown spend parameter");
        }
        let get = |key| params.get(key).map(String::as_str);
        let (range, dates, days) = match (get("range"), get("date"), get("from"), get("to")) {
            (value, None, None, None) => match value.unwrap_or("today") {
                "today" => (Some("today"), None, 1),
                "7d" => (Some("7d"), None, 7),
                "30d" => (Some("30d"), None, 30),
                "90d" => (Some("90d"), None, 90),
                _ => return Err("range must be today, 7d, 30d or 90d"),
            },
            (None, Some(raw), None, None) => {
                let day = date(raw)?;
                (None, Some((day, day)), 1)
            }
            (None, None, Some(from), Some(to)) => {
                let (from, to) = (date(from)?, date(to)?);
                let days = (to - from).num_days() + 1;
                if !(1..=90).contains(&days) {
                    return Err("from and to must enclose 1 to 90 days");
                }
                (None, Some((from, to)), days as u64)
            }
            _ => return Err("use range, date, or both from and to"),
        };
        let granularity = match get("granularity") {
            None if days <= 2 => Granularity::Hour,
            None | Some("day") => Granularity::Day,
            Some("hour") if days <= 7 => Granularity::Hour,
            _ => return Err("granularity must be day, or hour for up to seven days"),
        };
        let now = utc(now).ok_or("clock out of bounds")?;
        let tz = get("tz").unwrap_or("UTC");
        let (first, last) = dates
            .map(|(a, b)| (a.year(), b.year()))
            .unwrap_or((now.year(), now.year()));
        let segments = segments(tz, first - 2, last + 2).ok_or("invalid timezone")?;
        let local_today = || {
            let period = segments
                .iter()
                .find(|s| now.timestamp_millis() < s.end)
                .expect("last timezone segment has no end");
            now.with_timezone(&period.offset).date_naive()
        };
        let (from, to) = dates.unwrap_or_else(|| {
            let to = local_today();
            (to - Days::new(days - 1), to)
        });
        let prior = from - Days::new(days);
        let baseline = from - Days::new(7);
        let end = to + Days::new(1);
        let mut buckets = Vec::new();
        for (period, from, to) in [
            ("current", from, end),
            ("prior", prior, from),
            ("baseline", baseline, from),
        ] {
            let step = if period == "current" && granularity == Granularity::Hour {
                HOUR_MS
            } else {
                DAY_MS
            };
            // A local hour can be missing or repeated. Intersect each local
            // bucket with each applicable UTC offset segment.
            for segment in &segments {
                let shift = i64::from(segment.offset.local_minus_utc()) * 1000;
                let begin = (midnight(from) - shift).max(segment.start);
                let end = (midnight(to) - shift).min(segment.end);
                let mut cursor = begin;
                while cursor < end {
                    let local_floor = (cursor + shift).div_euclid(step) * step;
                    let next = end.min(local_floor + step - shift);
                    let local = utc(local_floor).ok_or("date out of bounds")?;
                    let label = if step == HOUR_MS {
                        format!("{}{}", local.format("%Y-%m-%dT%H:00"), segment.offset)
                    } else {
                        local.date_naive().to_string()
                    };
                    buckets.push(Bucket {
                        period,
                        label,
                        start: cursor,
                        end: next,
                    });
                    cursor = next;
                }
            }
        }
        Ok(Self {
            range,
            from,
            to,
            granularity,
            tz: tz.to_owned(),
            buckets,
        })
    }

    pub(crate) fn granularity(&self) -> &'static str {
        self.granularity.label()
    }

    pub(crate) fn bounds(&self, as_of: i64) -> Option<(String, String)> {
        let mut current = self.buckets.iter().filter(|b| b.period == "current");
        // A timezone change can skip a whole civil date.
        let start = current.next().or_else(|| {
            self.buckets
                .iter()
                .filter(|b| b.period != "current")
                .max_by_key(|b| b.end)
        })?;
        let end = current.next_back().unwrap_or(start).end.min(as_of);
        let start = if start.period == "current" {
            start.start
        } else {
            start.end
        };
        Some((timestamp(start)?, timestamp(end)?))
    }

    pub(crate) fn scan_dates(&self, now: i64) -> impl Iterator<Item = String> + '_ {
        self.buckets
            .iter()
            .filter(move |bucket| bucket.start < now)
            .flat_map(move |bucket| {
                let from = bucket.start.div_euclid(DAY_MS);
                let to = (bucket.end.min(now) - 1).div_euclid(DAY_MS);
                (from..=to)
                    .filter_map(|day| utc(day * DAY_MS).map(|dt| dt.date_naive().to_string()))
            })
    }

    pub(crate) fn compaction_grid(&self) -> (i64, i64) {
        // Anchor the grid to a calendar edge so fixed-offset daily windows
        // can use day-sized groups. IANA transitions can have second precision.
        let origin = self.buckets[0].start;
        let grain = [DAY_MS, HOUR_MS, 900_000, 60_000, 1_000]
            .into_iter()
            .find(|grain| {
                self.buckets.iter().all(|bucket| {
                    (bucket.start - origin) % grain == 0 && (bucket.end - origin) % grain == 0
                })
            })
            .expect("calendar edges have second precision");
        (origin.rem_euclid(grain), grain)
    }

    pub(crate) fn watermark(&self, now: i64) -> i64 {
        self.buckets
            .iter()
            .filter(|b| b.period == "current" && b.end > now)
            .map(|b| if b.start > now { b.start } else { b.end })
            .min()
            .unwrap_or(i64::MAX)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shanghai_and_dst_windows_use_local_days() {
        let now = DateTime::parse_from_rfc3339("2026-12-03T20:30:00Z")
            .unwrap()
            .timestamp_millis();
        let inputs = |values: &[(&str, &str)]| {
            values
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let window = Window::parse(&inputs(&[("tz", "Asia/Shanghai")]), now).unwrap();
        assert_eq!(window.from.to_string(), "2026-12-04");
        assert_eq!(window.buckets[0].label, "2026-12-04T00:00+08:00");
        assert_eq!(window.buckets[0].start, now - 4 * HOUR_MS - HOUR_MS / 2);

        let window = Window::parse(
            &inputs(&[("tz", "America/New_York"), ("date", "2026-11-01")]),
            now,
        )
        .unwrap();
        let labels: Vec<_> = window
            .buckets
            .iter()
            .filter(|b| b.period == "current")
            .map(|b| b.label.as_str())
            .collect();
        assert_eq!(labels.len(), 25);
        assert_eq!(
            &labels[1..3],
            &["2026-11-01T01:00-04:00", "2026-11-01T01:00-05:00"]
        );
        for invalid in ["Asia/NoSuchZone", "+24:00", "+02:90", "../UTC", "Europe/.."] {
            assert!(Window::parse(&inputs(&[("tz", invalid)]), now).is_err());
        }
    }

    #[test]
    fn today_prior_uses_as_of_elapsed_time_and_caps_at_prior_day_end() {
        let inputs = |values: &[(&str, &str)]| {
            values
                .iter()
                .map(|(k, v)| (k.to_string(), v.to_string()))
                .collect()
        };
        let stamp = |value: &str| {
            DateTime::parse_from_rfc3339(value)
                .unwrap()
                .timestamp_millis()
        };

        let mut window = Window::parse(
            &inputs(&[("range", "today"), ("tz", "Asia/Shanghai")]),
            stamp("2026-12-03T12:00:00Z"),
        )
        .unwrap();
        let prior_start = window
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "prior")
            .map(|bucket| bucket.start)
            .min()
            .unwrap();
        let prior_end = window
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "prior")
            .map(|bucket| bucket.end)
            .max()
            .unwrap();
        let current_start = window
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "current")
            .map(|bucket| bucket.start)
            .min()
            .unwrap();
        window.clamp_today_prior(current_start - 1);
        assert!(!window.buckets.iter().any(|bucket| bucket.period == "prior"));

        for (zone, current_day, prior_hours, current_hours) in [
            ("America/New_York", "2026-03-09T00:00:00-04:00", 23, 24),
            ("America/New_York", "2026-11-01T00:00:00-04:00", 24, 25),
        ] {
            let mut window = Window::parse(
                &inputs(&[("range", "today"), ("tz", zone)]),
                stamp(current_day),
            )
            .unwrap();
            let prior_start = window
                .buckets
                .iter()
                .filter(|bucket| bucket.period == "prior")
                .map(|bucket| bucket.start)
                .min()
                .unwrap();
            let prior_end = window
                .buckets
                .iter()
                .filter(|bucket| bucket.period == "prior")
                .map(|bucket| bucket.end)
                .max()
                .unwrap();
            assert_eq!(prior_end - prior_start, prior_hours * HOUR_MS);
            let current_start = window
                .buckets
                .iter()
                .filter(|bucket| bucket.period == "current")
                .map(|bucket| bucket.start)
                .min()
                .unwrap();
            let current_end = window
                .buckets
                .iter()
                .filter(|bucket| bucket.period == "current")
                .map(|bucket| bucket.end)
                .max()
                .unwrap();
            assert_eq!(current_end - current_start, current_hours * HOUR_MS);
            let mut interior = window.clone();
            interior.clamp_today_prior(current_start + 5 * HOUR_MS);
            assert_eq!(
                interior
                    .buckets
                    .iter()
                    .filter(|bucket| bucket.period == "prior")
                    .map(|bucket| bucket.end)
                    .max(),
                Some(prior_start + 5 * HOUR_MS)
            );
            let elapsed = if current_day.starts_with("2026-03-09") {
                23 * HOUR_MS + HOUR_MS / 2
            } else {
                24 * HOUR_MS + HOUR_MS / 2
            };
            window.clamp_today_prior(current_start + elapsed);
            assert_eq!(
                window
                    .buckets
                    .iter()
                    .filter(|bucket| bucket.period == "prior")
                    .map(|bucket| bucket.end)
                    .max(),
                Some(prior_end)
            );
        }

        // Explicit dates do not acquire the range=today cutoff.
        let mut explicit = Window::parse(
            &inputs(&[("date", "2026-12-03"), ("tz", "Asia/Shanghai")]),
            stamp("2026-12-03T12:00:00Z"),
        )
        .unwrap();
        let full_prior = explicit
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "prior")
            .map(|bucket| bucket.end)
            .max()
            .unwrap();
        explicit.clamp_today_prior(stamp("2026-12-03T00:15:00Z"));
        assert_eq!(
            explicit
                .buckets
                .iter()
                .filter(|bucket| bucket.period == "prior")
                .map(|bucket| bucket.end)
                .max(),
            Some(full_prior)
        );
        let mut week = Window::parse(
            &inputs(&[("range", "7d"), ("tz", "Asia/Shanghai")]),
            stamp("2026-12-03T12:00:00Z"),
        )
        .unwrap();
        let week_start = week
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "prior")
            .map(|bucket| bucket.start)
            .min()
            .unwrap();
        let week_end = week
            .buckets
            .iter()
            .filter(|bucket| bucket.period == "prior")
            .map(|bucket| bucket.end)
            .max()
            .unwrap();
        week.clamp_today_prior(stamp("2026-12-03T00:15:00Z"));
        assert_eq!(
            week.buckets
                .iter()
                .filter(|bucket| bucket.period == "prior")
                .map(|bucket| bucket.start)
                .min(),
            Some(week_start)
        );
        assert_eq!(
            week.buckets
                .iter()
                .filter(|bucket| bucket.period == "prior")
                .map(|bucket| bucket.end)
                .max(),
            Some(week_end)
        );
        assert!(prior_end > prior_start);
    }
}
