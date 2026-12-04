use std::sync::LazyLock;

use chrono::{DateTime, NaiveDate, NaiveTime, TimeDelta};
use regex::Regex;

use super::{Extractor, MessageContext};
use crate::t3_wb_msg::{FOOTER, plain_lines, without_preamble};
use semon_asi::projection::t3::EtaExtract;

const MINUTE_MS: i64 = 60_000;
const MAX_MINUTES: i64 = 7 * 24 * 60;

static ABSOLUTE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r"\b(?:([0-9]{4}-[0-9]{2}-[0-9]{2})([T ]))?([0-9]{2}:[0-9]{2})(:[0-9]{2})?(Z| UTC)\b",
    )
    .unwrap()
});
static ETA_LABEL: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"(?i)\beta:\s*$").unwrap());
static RETROSPECTIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b(?:as of|since|started|sent|created|merged|completed|resolved|closed|report:\s+next by|heartbeat)\b").unwrap()
});
static DURATION: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"(?i)\b([0-9]+(?:\.[0-9]+)?)(?:\s*-\s*([0-9]+))?\s*(minutes?|mins?|m|hours?|hrs?|h)(?:([0-9]+)m)?\b").unwrap()
});
static DURATION_CUE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"(?i)(?:\b(?:in|eta)\s*:?\s*~?\s*|~\s*)$").unwrap());
static SENTENCE_BREAK: LazyLock<Regex> = LazyLock::new(|| Regex::new(r"[.!?]\s+").unwrap());
static PRIVATE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(
        r#"(?ix)
        \b(?:https?|ssh|ftp|file)://[^\s<>"']+
        | (?:[a-z]:\\|~?/|\.{1,2}/)[^\s<>"']+
        | \b[\w.-]+(?:[/\\][\w.-]+)+
        | \b[0-9a-f]{8}(?:-[0-9a-f]{4}){3}-[0-9a-f]{12}\b
        | \b(?:0x)?[0-9a-f]{8,}\b
        | \b(?:bearer\s+|(?:token|api[-_]?key|secret|password)\s*[:=]\s*)[^\s<>"']+
        | \b(?:sk-|gh[pousr]_|github_pat_|xox[baprs]-)[\w-]+
        | \b[a-z0-9_+/=-]{24,}\b
        | \beyJ[\w.-]+
    "#,
    )
    .unwrap()
});

pub(crate) struct EtaExtractor;

#[derive(Default)]
struct AbsoluteCandidates {
    first: Option<i64>,
    min: i64,
    max: i64,
}

impl AbsoluteCandidates {
    fn add(&mut self, due: i64) {
        if self.first.is_none() {
            self.first = Some(due);
            self.min = due;
            self.max = due;
        } else {
            self.min = self.min.min(due);
            self.max = self.max.max(due);
        }
    }

    fn ambiguous(&self) -> bool {
        self.max - self.min > 5 * MINUTE_MS
    }
}

impl Extractor for EtaExtractor {
    type Prediction = EtaExtract;

    fn name(&self) -> &'static str {
        "eta"
    }

    fn version(&self) -> &'static str {
        "eta-v1"
    }

    fn gate(&self, body: &str) -> bool {
        body.as_bytes().windows(2).any(|pair| {
            pair[0].is_ascii_digit()
                && (pair[1].is_ascii_whitespace()
                    || matches!(pair[1].to_ascii_lowercase(), b':' | b'h' | b'm'))
        })
    }

    fn parse(&self, message: &MessageContext<'_>) -> Option<EtaExtract> {
        let mut absolute = AbsoluteCandidates::default();
        let mut labeled = AbsoluteCandidates::default();
        let mut relative = None;
        for line in body_lines(message.body) {
            for fields in ABSOLUTE.captures_iter(line) {
                let matched = fields.get(0)?;
                let prefix = &line[..matched.start()];
                if retrospective(prefix) {
                    continue;
                }
                if let Some(due) = absolute_utc(&fields, message.observed_at) {
                    absolute.add(due);
                    if ETA_LABEL.is_match(prefix) {
                        labeled.add(due);
                    }
                }
            }
            relative = relative.or_else(|| relative_minutes(line));
        }
        let selected = if labeled.first.is_some() {
            labeled
        } else {
            absolute
        };
        let relative_due =
            relative.and_then(|minutes| message.observed_at.checked_add(minutes * MINUTE_MS));
        let (due, method, confidence, mismatch) = match (selected.first, relative_due) {
            (Some(_), _) if selected.ambiguous() => (None, "ambiguous_absolute", "low", None),
            (Some(absolute), Some(relative)) => {
                let mismatch = (absolute - relative) / MINUTE_MS;
                let (method, confidence) = if mismatch.abs() > 5 {
                    ("absolute_preferred_mismatch", "medium")
                } else {
                    ("absolute_and_relative_agree", "high")
                };
                (Some(absolute), method, confidence, Some(mismatch))
            }
            (Some(absolute), None) => (Some(absolute), "absolute_utc", "high", None),
            (None, Some(relative)) => (Some(relative), "relative_offset", "medium", None),
            (None, None) => return None,
        };
        Some(EtaExtract {
            message_id: message.message_id.to_owned(),
            thread_id: message.thread_id.to_owned(),
            observed_at: message.observed_at,
            due_at_utc: due,
            method: method.into(),
            confidence: confidence.into(),
            relative_minutes: relative,
            mismatch_minutes: mismatch,
        })
    }

    // Reserved for a fallback consumer. The deterministic ingest path never calls it.
    fn redact_for_fallback(&self, body: &str) -> Option<String> {
        let line = body_lines(body).find(|line| {
            self.gate(line) && (ABSOLUTE.is_match(line) || relative_minutes(line).is_some())
        })?;
        let sentence = SENTENCE_BREAK
            .split(line)
            .find(|text| ABSOLUTE.is_match(text) || relative_minutes(text).is_some())?;
        let scrubbed = PRIVATE.replace_all(sentence.trim(), "[REDACTED]");
        Some(scrubbed.chars().take(240).collect())
    }
}

fn body_lines(body: &str) -> impl Iterator<Item = &str> {
    let body = without_preamble(body).trim_end();
    let body = match body.lines().next_back() {
        Some(last) if last.starts_with(FOOTER) => &body[..body.len() - last.len()],
        _ => body,
    };
    plain_lines(body)
}

fn retrospective(prefix: &str) -> bool {
    let start = prefix
        .char_indices()
        .rev()
        .nth(23)
        .map_or(0, |(start, _)| start);
    RETROSPECTIVE.is_match(&prefix[start..])
}

fn absolute_utc(fields: &regex::Captures<'_>, observed_at: i64) -> Option<i64> {
    let clock = &fields[3];
    let zone = &fields[5];
    if fields
        .get(2)
        .is_some_and(|separator| separator.as_str() == "T")
        && zone != "Z"
    {
        return None;
    }
    let time = if let Some(seconds) = fields.get(4) {
        if fields.get(1).is_none() || zone != "Z" || seconds.as_str() == ":60" {
            return None;
        }
        NaiveTime::parse_from_str(&format!("{clock}{}", seconds.as_str()), "%H:%M:%S").ok()?
    } else {
        NaiveTime::parse_from_str(clock, "%H:%M").ok()?
    };
    if let Some(day) = fields.get(1) {
        return Some(
            NaiveDate::parse_from_str(day.as_str(), "%Y-%m-%d")
                .ok()?
                .and_time(time)
                .and_utc()
                .timestamp_millis(),
        );
    }
    let date = DateTime::from_timestamp_millis(observed_at)?.date_naive();
    let mut due = date.and_time(time);
    if due.and_utc().timestamp_millis() < observed_at - 15 * MINUTE_MS {
        due = due.checked_add_signed(TimeDelta::days(1))?;
    }
    Some(due.and_utc().timestamp_millis())
}

fn relative_minutes(line: &str) -> Option<i64> {
    DURATION.captures_iter(line).find_map(|fields| {
        let matched = fields.get(0)?;
        let prefix = &line[..matched.start()];
        // Avoid matching the tail of malformed numbers such as "-30m" or "1.2.5h".
        if prefix.ends_with(['.', '-', '+']) || retrospective(prefix) {
            return None;
        }
        let first: f64 = fields[1].parse().ok()?;
        let range = fields.get(2);
        let compact = fields.get(4);
        let hours = fields[3].starts_with(['h', 'H']);
        let decimal = fields[1].contains('.');
        if !DURATION_CUE.is_match(prefix)
            && range.is_none()
            && compact.is_none()
            && !(decimal && hours)
        {
            return None;
        }
        let mut minutes = if let Some(end) = range {
            let end: f64 = end.as_str().parse().ok()?;
            if end < first {
                return None;
            }
            (first + end) / 2.0
        } else {
            first
        } * if hours { 60.0 } else { 1.0 };
        if let Some(part) = compact {
            let part: u8 = part.as_str().parse().ok()?;
            if !hours || part >= 60 || range.is_some() || decimal {
                return None;
            }
            minutes += f64::from(part);
        }
        (1.0..=MAX_MINUTES as f64)
            .contains(&minutes)
            .then(|| minutes.round() as i64)
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    const OBSERVED: i64 = 1796112000000; // 2026-12-01 08:00 UTC

    fn extract(body: &str) -> Option<EtaExtract> {
        EtaExtractor.join(&MessageContext {
            message_id: "message",
            thread_id: "thread",
            observed_at: OBSERVED,
            body,
        })
    }

    #[test]
    fn absolute_wins_and_records_agreement_or_mismatch() {
        let eta = extract("ETA: 2026-12-01T08:40:30Z (in 20m)").unwrap();
        assert_eq!(eta.due_at_utc, Some(OBSERVED + 40 * MINUTE_MS + 30_000));
        assert_eq!(eta.relative_minutes, Some(20));
        assert_eq!(eta.mismatch_minutes, Some(20));
        assert_eq!(eta.method, "absolute_preferred_mismatch");
        assert_eq!(eta.confidence, "medium");

        let eta = extract("ETA: 2026-12-01 08:20 UTC (~25m)").unwrap();
        assert_eq!(eta.due_at_utc, Some(OBSERVED + 20 * MINUTE_MS));
        assert_eq!(eta.mismatch_minutes, Some(-5));
        assert_eq!(eta.method, "absolute_and_relative_agree");
        assert_eq!(eta.confidence, "high");
    }

    #[test]
    fn anchors_bare_times_and_prefers_an_explicit_label() {
        for (body, offset) in [
            ("Expected by 07:45Z", -15),
            ("Expected by 07:44 UTC", 24 * 60 - 16),
            ("ETA: 09:00Z or maybe 09:45Z", 60),
            ("First pass by 09:30Z\nETA: 10:00Z", 120),
        ] {
            let eta = extract(body).unwrap();
            assert_eq!(
                eta.due_at_utc,
                Some(OBSERVED + offset * MINUTE_MS),
                "{body}"
            );
            assert_eq!(eta.method, "absolute_utc");
        }
        let eta = extract("First pass by 09:30Z or maybe 10:00Z").unwrap();
        assert_eq!(eta.method, "ambiguous_absolute");
        assert_eq!(eta.confidence, "low");
        assert_eq!(eta.due_at_utc, None);
    }

    #[test]
    fn recognizes_bounded_relative_forms() {
        for (body, minutes) in [
            ("ready in ~12 minutes", 12),
            ("ETA ~3hrs", 180),
            ("ETA: 1h20m", 80),
            ("ETA: 1.5h", 90),
            ("20-30m", 25),
            ("~2h", 120),
            ("in 168h", MAX_MINUTES),
        ] {
            let eta = extract(body).unwrap();
            assert_eq!(eta.relative_minutes, Some(minutes), "{body}");
            assert_eq!(eta.due_at_utc, Some(OBSERVED + minutes * MINUTE_MS));
            assert_eq!(eta.method, "relative_offset");
        }
        for body in [
            "in 0m",
            "in 169h",
            "in 30-20m",
            "in 1h99m",
            "in -50m",
            "in 0.01h",
        ] {
            assert!(extract(body).is_none(), "{body}");
        }
    }

    #[test]
    fn excludes_history_quoted_code_preamble_and_footer() {
        for prefix in [
            "as of",
            "since",
            "started",
            "sent",
            "created",
            "merged",
            "completed",
            "resolved",
            "closed",
            "report: next by",
            "heartbeat",
        ] {
            assert!(extract(&format!("{prefix} 08:40Z")).is_none(), "{prefix}");
        }
        for body in [
            "> ETA: 08:40Z",
            "```shell\nETA: 08:40Z\n```",
            "~~~\nETA: 08:40Z",
            "read this\n-- WB_MSG kind=task eta=2026-12-01T08:40Z\n\n",
            "[T3 Code: the agent in T3 thread \"08:40Z\" sent this message, not the user.]\n\nread this",
            "ETA 2026-02-30T09:00Z",
            "ETA 2026-12-01T24:00Z",
            "ETA 2026-12-01T09:00:60Z",
        ] {
            assert!(extract(body).is_none(), "{body}");
        }
        assert_eq!(
            extract("> 08:40Z\nETA: 09:00Z").unwrap().relative_minutes,
            None
        );
    }

    #[test]
    fn fallback_redacts_before_truncation() {
        let text = format!(
            "> ETA: 09:00Z quoted\nUnrelated sentence. ETA: in 5m {} https://example.com/private /home/name/private ./local/file C:\\private\\file 123e4567-e89b-12d3-a456-426614174000 deadbeef token=shortvalue ghp_123example",
            "a ".repeat(15)
        );
        let redacted = EtaExtractor.redact_for_fallback(&text).unwrap();
        assert!(redacted.starts_with("ETA: in 5m"));
        assert_eq!(redacted.matches("[REDACTED]").count(), 8, "{redacted}");
        assert!(redacted.chars().count() <= 240);
        let long = format!("ETA: in 5m {}", "你".repeat(500));
        assert_eq!(
            EtaExtractor
                .redact_for_fallback(&long)
                .unwrap()
                .chars()
                .count(),
            240
        );
    }
}
