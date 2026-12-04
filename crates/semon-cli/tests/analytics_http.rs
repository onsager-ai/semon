#![cfg(feature = "asi-query")]

use std::{
    io::{BufRead, BufReader, Read, Write},
    net::TcpStream,
    path::Path,
    process::{Child, Output, Stdio},
    sync::mpsc,
    thread,
    time::Duration,
};

use serde_json::Value;

#[path = "../../../tests/support/native_home_cli.rs"]
mod fixture;

const SEMON: &str = env!("CARGO_BIN_EXE_semon");
const PUBLIC_HOST: &str = "semon.onsager.ai";
const TAILNET_HOST: &str = "hp-code-2.tail6262a7.ts.net:8737";

struct Receiver {
    child: Child,
    address: String,
}

impl Receiver {
    fn start(home: &fixture::Fixture, dir: &Path, cache: &Path) -> Self {
        let mut child = home
            .command(SEMON)
            .args(["receive", "--listen", "127.0.0.1:0", "--dir"])
            .arg(dir)
            .arg("--cache")
            .arg(cache)
            .args([
                "--public-url",
                "https://semon.onsager.ai",
                "--public-url",
                "https://hp-code-2.tail6262a7.ts.net:8737",
            ])
            .env("SEMON_PRICING_REFRESH", "off")
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let stderr = child.stderr.take().unwrap();
        let mut receiver = Self {
            child,
            address: String::new(),
        };
        let (send, lines) = mpsc::channel();
        thread::spawn(move || {
            for line in BufReader::new(stderr).lines().map_while(Result::ok) {
                eprintln!("{line}");
                let _ = send.send(line);
            }
        });
        loop {
            let line = lines.recv_timeout(Duration::from_secs(30)).unwrap();
            if let Some(address) = line.strip_prefix("semon receive: listening on http://") {
                receiver.address = address.split_once(',').unwrap().0.to_owned();
                return receiver;
            }
        }
    }

    fn request(&self, method: &str, path: &str, host: &str, token: Option<&str>) -> HttpReply {
        self.request_with_origin(method, path, host, token, None)
    }

    fn request_with_origin(
        &self,
        method: &str,
        path: &str,
        host: &str,
        token: Option<&str>,
        origin: Option<&str>,
    ) -> HttpReply {
        let mut connection = TcpStream::connect(&self.address).unwrap();
        connection
            .set_read_timeout(Some(Duration::from_secs(20)))
            .unwrap();
        let body = if method == "POST" { "{}" } else { "" };
        write!(
            connection,
            "{method} {path} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\nContent-Type: application/json\r\nContent-Length: {}\r\n",
            body.len(),
        )
        .unwrap();
        if let Some(token) = token {
            write!(connection, "Authorization: Bearer {token}\r\n").unwrap();
        }
        if let Some(origin) = origin {
            write!(connection, "Origin: {origin}\r\n").unwrap();
        }
        write!(connection, "\r\n{body}").unwrap();
        let mut response = Vec::new();
        connection.read_to_end(&mut response).unwrap();
        let separator = response.windows(4).position(|b| b == b"\r\n\r\n").unwrap();
        let headers = String::from_utf8(response[..separator].to_vec()).unwrap();
        let status = headers.split_whitespace().nth(1).unwrap().parse().unwrap();
        let body = &response[separator + 4..];
        let body = if headers
            .lines()
            .any(|line| line.eq_ignore_ascii_case("transfer-encoding: chunked"))
        {
            serde_json::from_reader(chunked_transfer::Decoder::new(body)).unwrap()
        } else {
            serde_json::from_slice(body).unwrap()
        };
        HttpReply {
            status,
            headers,
            body,
        }
    }
}

impl Drop for Receiver {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

struct HttpReply {
    status: u16,
    headers: String,
    body: Value,
}

fn successful(output: Output) -> Vec<u8> {
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    output.stdout
}

fn stable_report(mut value: Value) -> Value {
    value.as_object_mut().unwrap().remove("generated_at_utc");
    let completeness = if value["schema"] == "semon-analytics-spend/v1" {
        let freshness = value["freshness"].as_object_mut().unwrap();
        freshness.remove("generated_at_utc");
        freshness.remove("elapsed_day_fraction");
        value["totals"]["eod_projection"]
            .as_object_mut()
            .unwrap()
            .retain(|key, _| key.ends_with("_prev_7d_daily_usd"));
        let completeness = &mut value["completeness"];
        completeness
            .as_object_mut()
            .unwrap()
            .remove("generated_at_utc");
        completeness
    } else {
        &mut value
    };
    for source in completeness["sources"]
        .as_object_mut()
        .unwrap()
        .values_mut()
    {
        if source["lag_minutes"].is_number() {
            source.as_object_mut().unwrap().remove("lag_minutes");
        }
    }
    value
}

fn assert_report_freshness(report: &Value) {
    let completeness = if report["schema"] == "semon-analytics-spend/v1" {
        let clock = report["generated_at_utc"].as_str().unwrap();
        let hours: f64 = clock[11..13].parse().unwrap();
        let minutes: f64 = clock[14..16].parse().unwrap();
        let seconds: f64 = clock[17..23].parse().unwrap();
        let elapsed = hours * 3600.0 + minutes * 60.0 + seconds;
        let fraction = &report["freshness"]["elapsed_day_fraction"];
        assert_eq!(
            *fraction,
            report["totals"]["eod_projection"]["elapsed_day_fraction"]
        );
        if elapsed < 600.0 {
            assert!(fraction.is_null());
        } else {
            assert!((fraction.as_f64().unwrap() - elapsed / 86_400.0).abs() < 1e-12);
        }
        &report["completeness"]
    } else {
        report
    };
    let sources = completeness["sources"].as_object().unwrap();
    assert_eq!(sources.len(), 5);
    for provider in ["claude", "codex"] {
        let source = &sources[provider];
        let last_ingest = source["last_ingest_utc"].as_str().unwrap();
        assert!(last_ingest.starts_with("2026-10-03T") && last_ingest.ends_with('Z'));
        assert!(source["lag_minutes"].as_f64().unwrap() >= 0.0);
    }
    for provider in ["antigravity", "kiro", "t3"] {
        let source = &sources[provider];
        assert_eq!(source.get("last_ingest_utc"), Some(&Value::Null));
        assert_eq!(source.get("lag_minutes"), Some(&Value::Null));
    }
}

#[test]
fn receiver_admits_only_read_bearers_and_picks_up_a_published_snapshot() {
    let home = fixture::Fixture::new();
    let cache = home.root.join("analytics-state/index.json");
    let dir = home.root.join("receiver");
    let receiver = Receiver::start(&home, &dir, &cache);
    let token_command = |arguments: &[&str]| {
        successful(
            home.command(SEMON)
                .args(["token", "--dir"])
                .arg(&dir)
                .args(arguments)
                .output()
                .unwrap(),
        )
    };
    let tokens = String::from_utf8(token_command(&[])).unwrap();
    let read_token = tokens
        .lines()
        .find_map(|line| line.split_once("?t=").map(|(_, token)| token))
        .unwrap();
    let snapshot_token = String::from_utf8(token_command(&["--snapshot"])).unwrap();
    let credential = Some(read_token);
    let local = &receiver.address;

    for (host, origin) in [
        (PUBLIC_HOST, "https://semon.onsager.ai"),
        (TAILNET_HOST, "https://hp-code-2.tail6262a7.ts.net:8737"),
    ] {
        let reply = receiver.request_with_origin(
            "GET",
            "/api/session-sources",
            host,
            credential,
            Some(origin),
        );
        assert_eq!(reply.status, 200, "{host}: {}", reply.body);
    }
    assert_eq!(
        receiver
            .request_with_origin(
                "GET",
                "/api/session-sources",
                "evil.example",
                credential,
                Some("https://evil.example"),
            )
            .status,
        403
    );
    assert_eq!(
        receiver
            .request_with_origin(
                "GET",
                "/api/session-sources",
                TAILNET_HOST,
                credential,
                Some("https://semon.onsager.ai"),
            )
            .status,
        403
    );

    for report in ["spend", "completeness"] {
        let path = format!("/api/analytics/{report}");
        for token in [None, Some(snapshot_token.trim())] {
            assert_eq!(receiver.request("GET", &path, local, token).status, 403);
        }
        let missing = receiver.request("GET", &path, local, credential);
        assert_eq!(missing.status, 503);
        assert_eq!(missing.body["error"]["code"], "capability_unavailable");
        for key in ["t", "%74"] {
            let url = format!("{path}?{key}={read_token}");
            let refused = receiver.request("GET", &url, local, credential);
            assert_eq!(refused.status, 403);
            assert!(!refused.headers.to_ascii_lowercase().contains("set-cookie"));
            assert_eq!(receiver.request("GET", &url, local, None).status, 403);
        }
        assert_eq!(
            receiver
                .request("GET", &format!("{path}?extra=1"), local, credential)
                .status,
            400
        );
        assert_eq!(
            receiver.request("POST", &path, local, credential).status,
            405
        );
    }

    successful(
        home.command(SEMON)
            .args(["analytics", "materialize", "--all", "--proc-root"])
            .arg(home.root.join("empty-proc"))
            .arg("--cache")
            .arg(&cache)
            .arg("--machines")
            .arg(&dir)
            .output()
            .unwrap(),
    );

    for report in ["spend", "completeness"] {
        let path = format!("/api/analytics/{report}");
        let cli: Value = serde_json::from_slice(&successful(
            home.command(SEMON)
                .args(["analytics", report, "--json", "--cache"])
                .arg(&cache)
                .arg("--machines")
                .arg(&dir)
                .output()
                .unwrap(),
        ))
        .unwrap();
        assert_eq!(cli["schema"], format!("semon-analytics-{report}/v1"));
        assert_report_freshness(&cli);
        for host in [local.as_str(), PUBLIC_HOST] {
            let reply = receiver.request("GET", &path, host, credential);
            assert_eq!(reply.status, 200, "{}", reply.body);
            assert!(
                reply
                    .headers
                    .lines()
                    .any(|line| line.eq_ignore_ascii_case("cache-control: no-store"))
            );
            assert_report_freshness(&reply.body);
            assert_eq!(stable_report(reply.body), stable_report(cli.clone()));
        }
    }

    for (method, path) in [
        ("GET", "/api/asi/schema"),
        ("POST", "/api/asi/sql"),
        ("POST", "/api/asi/search"),
        ("POST", "/api/asi/view"),
    ] {
        let reply = receiver.request(method, path, local, credential);
        assert_eq!(reply.status, 503);
        assert_eq!(reply.body["error"]["code"], "capability_unavailable");
    }

    let tokens = String::from_utf8(token_command(&["--list"])).unwrap();
    let id = tokens
        .lines()
        .find(|line| line.ends_with("\tread"))
        .unwrap()
        .split('\t')
        .next()
        .unwrap();
    token_command(&["--revoke", id]);
    for report in ["spend", "completeness"] {
        let path = format!("/api/analytics/{report}");
        assert_eq!(
            receiver.request("GET", &path, local, credential).status,
            403
        );
    }
}
