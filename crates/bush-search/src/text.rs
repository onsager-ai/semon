//! Redaction operates on decoded text, before character limits are applied.

const LONG_BASE64_RUN: usize = 128;

pub fn redact_metadata(text: &str) -> String {
    redact(text.as_bytes().to_vec())
}

pub fn sanitize_body(text: &str) -> String {
    redact(strip_blobs(text).into_bytes())
}

fn redact(mut bytes: Vec<u8>) -> String {
    semon_sessions::redact::redact(&mut bytes);
    String::from_utf8(bytes).expect("push redaction preserves UTF-8")
}

pub fn truncate(text: &str, max_chars: usize) -> String {
    if max_chars == 0 {
        return String::new();
    }
    if let Some((end, _)) = text.char_indices().nth(max_chars)
        && let Some((last, _)) = text[..end].char_indices().next_back()
    {
        return format!("{}…", &text[..last]);
    }
    text.to_owned()
}

// Scan a whole candidate so a mixed-alphabet token cannot be stripped in pieces.
fn blob_candidate(byte: u8) -> bool {
    byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/' | b'-' | b'_' | b'=')
}

fn standalone_base64(run: &[u8]) -> bool {
    let end = run
        .iter()
        .rposition(|byte| *byte != b'=')
        .map_or(0, |index| index + 1);
    let payload = &run[..end];
    let padding = run.len() - payload.len();
    if padding > 2 || payload.len() % 4 == 1 || (padding != 0 && !run.len().is_multiple_of(4)) {
        return false;
    }
    let standard = payload
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'/'));
    let url_safe = payload
        .iter()
        .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'));
    (standard || url_safe) && !looks_like_path(payload)
}

fn looks_like_path(run: &[u8]) -> bool {
    // Lowercase directory names at the start are a common path signal.
    let directory =
        |segment: &[u8]| segment.len() >= 3 && segment.iter().all(u8::is_ascii_lowercase);
    let mut segments = run.split(|byte| *byte == b'/');
    match (segments.next(), segments.next()) {
        (Some([]), Some(first)) => directory(first),
        (Some(first), Some(second)) => directory(first) && directory(second),
        _ => false,
    }
}

fn strip_blobs(text: &str) -> String {
    let mut output = String::with_capacity(text.len());
    let bytes = text.as_bytes();
    let mut start = 0;
    let mut cursor = 0;
    while cursor < bytes.len() {
        if bytes
            .get(cursor..cursor + 5)
            .is_some_and(|prefix| prefix.eq_ignore_ascii_case(b"data:"))
            && let Some(header_end) = bytes[cursor..]
                .iter()
                .position(|byte| matches!(byte, b',' | b'"' | b'\'' | b' ' | b'\t' | b'\n' | b'\r'))
                .map(|offset| cursor + offset)
            && bytes[header_end] == b','
            && bytes[cursor..header_end]
                .get((header_end - cursor).saturating_sub(7)..)
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b";base64"))
        {
            output.push_str(&text[start..cursor]);
            output.push_str("[blob]");
            cursor = header_end + 1;
            while cursor < bytes.len() && blob_candidate(bytes[cursor]) {
                cursor += 1;
            }
            start = cursor;
        } else if blob_candidate(bytes[cursor]) {
            let run = cursor;
            while cursor < bytes.len() && blob_candidate(bytes[cursor]) {
                cursor += 1;
            }
            if cursor - run >= LONG_BASE64_RUN && standalone_base64(&bytes[run..cursor]) {
                output.push_str(&text[start..run]);
                output.push_str("[blob]");
                start = cursor;
            }
        } else {
            cursor += 1;
        }
    }
    output.push_str(&text[start..]);
    output
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn strips_payloads_and_preserves_unicode() {
        let input = format!("文 data:image/png;base64,eHl6 {} end", "Z".repeat(128));
        assert_eq!(sanitize_body(&input), "文 [blob] [blob] end");
        assert_eq!(sanitize_body("data:,abc"), "data:,abc");
        assert_eq!(truncate("文字語", 2), "文…");
        assert_eq!(truncate("文字", 2), "文字");
    }

    #[test]
    fn preserves_path_segments_and_rejects_mixed_base64_alphabets() {
        let relative = format!(
            "claude/projects/{}/subagents/agent.jsonl",
            "fixture".repeat(20)
        );
        let mixed = "QUJD+/_-".repeat(20);
        assert_eq!(sanitize_body(&relative), relative);
        assert_eq!(sanitize_body(&mixed), mixed);
    }
}
