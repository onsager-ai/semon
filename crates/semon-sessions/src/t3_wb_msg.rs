//! Borrowed parsing of T3 sender notes and Workbench message footers.

use std::collections::HashMap;

use chrono::NaiveDateTime;
use semon_asi::projection::t3::{valid_token, valid_wb_kind};

pub(crate) const FOOTER: &str = "-- WB_MSG ";

#[derive(Debug)]
pub(crate) struct Footer<'a> {
    pub kind: &'a str,
    pub id: Option<&'a str>,
    pub re: Option<&'a str>,
    pub from_env: Option<&'a str>,
    pub from_thread: Option<&'a str>,
    pub sent: Option<i64>,
    pub eta: Option<i64>,
    pub goal: Option<&'a str>,
}

pub(crate) fn parse(text: &str) -> Option<Footer<'_>> {
    let last = text.trim_end().lines().next_back()?;
    let fields = last.strip_prefix(FOOTER)?;
    if !plain_lines(text.trim_end()).any(|line| std::ptr::eq(line, last)) {
        return None;
    }

    let mut pairs = HashMap::new();
    for token in fields.split_whitespace() {
        let (key, value) = token.split_once('=')?;
        if key.is_empty() || pairs.insert(key, value).is_some() {
            return None;
        }
    }
    let kind = *pairs.get("kind")?;
    if !valid_wb_kind(kind) {
        return None;
    }
    let id = pairs.get("id").copied();
    let re = pairs
        .get("re")
        .copied()
        .filter(|reference| *reference != "none");
    let goal = pairs.get("goal").copied().filter(|_| kind == "task");
    if [id, re, goal]
        .into_iter()
        .flatten()
        .any(|value| !valid_token(value) || value.chars().count() > 128)
    {
        return None;
    }

    let (from_env, from_thread) = match pairs.get("from").map(|from| from.split_once('/')) {
        Some(Some((env, thread))) if valid_token(env) && valid_token(thread) => {
            (Some(env), Some(thread))
        }
        Some(None) if valid_token(pairs["from"]) => (None, Some(pairs["from"])),
        None => (None, None),
        _ => return None,
    };
    Some(Footer {
        kind,
        id,
        re,
        from_env,
        from_thread,
        sent: pairs.get("sent").and_then(|value| minute_utc(value)),
        eta: pairs.get("eta").and_then(|value| minute_utc(value)),
        goal,
    })
}

fn minute_utc(value: &str) -> Option<i64> {
    const FORMAT: &str = "%Y-%m-%dT%H:%MZ";
    if value.len() != 17 || !value.is_ascii() {
        return None;
    }
    let time = NaiveDateTime::parse_from_str(value, FORMAT).ok()?;
    (time.format(FORMAT).to_string() == value).then(|| time.and_utc().timestamp_millis())
}

const AGENT_NOTE: &str = "[T3 Code: the agent in T3 thread \"";
const TOOLS_NOTE: &str =
    "[T3 Code: this message came through T3 Code's tools, not from the user typing in this chat.]";
const AGENT_SUFFIX: &str = " sent this message, not the user.]";

pub(crate) fn preamble_sender(text: &str) -> Option<&str> {
    let first = text.lines().next()?;
    let (id, tail) = first.strip_prefix(AGENT_NOTE)?.split_once('"')?;
    let location = tail.strip_suffix(AGENT_SUFFIX)?;
    if !location.is_empty() {
        let environment = location
            .strip_prefix(" on linked environment \"")?
            .strip_suffix('"')?;
        if !valid_token(environment) || environment.contains('"') {
            return None;
        }
    }
    valid_token(id).then_some(id)
}

pub(crate) fn without_preamble(text: &str) -> &str {
    if preamble_sender(text).is_some() || text.lines().next() == Some(TOOLS_NOTE) {
        text.split_once('\n').map_or("", |(_, body)| body)
    } else {
        text
    }
}

pub(crate) fn plain_lines(text: &str) -> impl Iterator<Item = &str> {
    let mut fence = None;
    text.lines().filter(move |line| {
        let trimmed = line.trim_start();
        if trimmed.starts_with('>') {
            return false;
        }
        let marker = trimmed.as_bytes().first().copied();
        if let Some(marker @ (b'`' | b'~')) = marker {
            let count = trimmed.bytes().take_while(|byte| *byte == marker).count();
            if count >= 3 {
                let suffix = &trimmed[count..];
                match fence {
                    None if marker == b'~' || !suffix.contains('`') => {
                        fence = Some((marker, count));
                        return false;
                    }
                    Some((open, length))
                        if marker == open && count >= length && suffix.trim().is_empty() =>
                    {
                        fence = None;
                        return false;
                    }
                    _ => {}
                }
            }
        }
        fence.is_none()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_task_footer_and_leaves_out_missing_or_irrelevant_fields() {
        let footer = parse("body\r\n-- WB_MSG kind=task from=env/thread id=a:1 re=none sent=2024-02-29T00:01Z eta=2024-03-01T23:59Z goal=week-1 extra=x\r\n \r\n").unwrap();
        assert_eq!(footer.kind, "task");
        assert_eq!(footer.id, Some("a:1"));
        assert_eq!(footer.re, None);
        assert_eq!(
            (footer.from_env, footer.from_thread),
            (Some("env"), Some("thread"))
        );
        assert_eq!(footer.sent, Some(1709164860000));
        assert_eq!(footer.eta, Some(1709337540000));
        assert_eq!(footer.goal, Some("week-1"));

        let footer =
            parse("-- WB_MSG kind=status from=native:codex:agent re=a:1 goal=ignored").unwrap();
        assert_eq!(footer.from_env, None);
        assert_eq!(footer.from_thread, Some("native:codex:agent"));
        assert_eq!(footer.re, Some("a:1"));
        assert_eq!(footer.goal, None);
        assert_eq!(footer.sent, None);
        assert_eq!(footer.eta, None);
    }

    #[test]
    fn rejects_malformed_or_quoted_footers() {
        for text in [
            "body\n-- WB_MSG kind=Task",
            "-- WB_MSG kind=task id=",
            "-- WB_MSG kind=task extra=1 extra=2",
            "-- WB_MSG id=abc",
            "-- WB_MSG kind=task from=/thread",
            "-- WB_MSG kind=task\nbody",
            "> -- WB_MSG kind=task",
            "````text\n```\n-- WB_MSG kind=task",
            "```text\n  ```text\n-- WB_MSG kind=task",
        ] {
            assert!(parse(text).is_none(), "{text:?}");
        }
        assert!(parse("```text\nexample\n```\n-- WB_MSG kind=task").is_some());
        for time in [
            "2023-02-29T00:01Z",
            "2024-01-01T24:01Z",
            "2024-01-01T00:60Z",
            "2024-01-01T00:01z",
            "2024-01-01T00:01:00Z",
        ] {
            let text = format!("-- WB_MSG kind=status eta={time} sent={time}");
            let footer = parse(&text).unwrap();
            assert_eq!((footer.sent, footer.eta), (None, None), "{time}");
        }
    }

    #[test]
    fn recognizes_native_and_linked_sender_notes() {
        let native = "[T3 Code: the agent in T3 thread \"local\" sent this message, not the user.]\r\n\r\nETA";
        let linked = "[T3 Code: the agent in T3 thread \"remote\" on linked environment \"env\" sent this message, not the user.]";
        assert_eq!(preamble_sender(native), Some("local"));
        assert_eq!(preamble_sender(linked), Some("remote"));
        assert_eq!(without_preamble(native), "\r\nETA");
        assert_eq!(
            preamble_sender("[T3 Code: the agent in T3 thread \"fake\"]"),
            None
        );
    }
}
