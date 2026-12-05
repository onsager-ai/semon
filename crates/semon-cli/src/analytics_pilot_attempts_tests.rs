use super::*;
use std::{fs, path::Path};

fn report_at(
    path: Option<&Path>,
    params: &BTreeMap<String, String>,
    load_runs: impl FnOnce(i64) -> Option<QueryResult>,
    now: DateTime<Utc>,
) -> Result<Value, Value> {
    super::report_at(
        &PilotEvents::new(path.map(Path::to_path_buf)),
        params,
        load_runs,
        now,
    )
}

const DISPATCHED: &str = "2026-12-03T00:00:00Z";
const STOPPED: &str = "2026-12-03T01:00:00Z";
const RETURNED: &str = "2026-12-03T02:00:00Z";

fn dispatch(id: &str) -> Value {
    json!({
        "schema": "awb-pilot/v1", "event": "dispatch", "ts_utc": DISPATCHED,
        "host": "runner", "attempt_id": id, "attempt_n": 1, "lane": "semon",
        "job_kind": "review", "tier": "sol", "model": "fixture-model", "est_min": 4,
        "parent_thread_id": null, "child_thread_id": null, "child_run_id": null,
    })
}

fn handback(id: &str, outcome: &str, ts: &str) -> Value {
    json!({
        "schema": "awb-pilot/v1", "event": "handback", "ts_utc": ts,
        "host": "runner", "attempt_id": id, "attempt_n": 1, "attempt_outcome": outcome,
        "failure_reason": null, "verdict": null, "head_sha": null, "wall_clock_ms": 3000,
    })
}

fn write_events(path: &Path, events: &[Value]) {
    let events = events.iter().map(Value::to_string).collect::<Vec<_>>();
    fs::write(path, events.join("\n")).unwrap();
}

fn now() -> DateTime<Utc> {
    "2026-12-04T12:00:00Z".parse().unwrap()
}

fn no_query(_: i64) -> Option<QueryResult> {
    panic!("report should not query ASI")
}

#[test]
fn folds_pilot_lifecycle_preserves_early_stop_and_reports_anomalies() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pilot.jsonl");
    let accepted = handback("aBC", "accepted", RETURNED);
    let mut unsupported = dispatch("future-schema");
    unsupported["schema"] = json!("awb-pilot/v2");
    let mut unknown_event = dispatch("unknown-event");
    unknown_event["event"] = json!("unknown");
    let mut bad_number = dispatch("bad-number");
    bad_number["attempt_n"] = json!(0);
    write_events(
        &path,
        &[
            dispatch("ABC"),
            dispatch("abc"),
            handback("abc", "early_stop", STOPPED),
            accepted.clone(),
            accepted,
            handback("abc", "failed", RETURNED),
            handback("orphan", "accepted", RETURNED),
            handback("blocked", "blocked", RETURNED),
            dispatch("flight"),
            dispatch("provisional"),
            handback("provisional", "early_stop", STOPPED),
            unsupported,
            unknown_event,
            bad_number,
        ],
    );
    use std::io::Write;
    fs::OpenOptions::new()
        .append(true)
        .open(&path)
        .unwrap()
        .write_all(b"\n \t\n{bad json}\n")
        .unwrap();
    let report = report_at(Some(&path), &BTreeMap::new(), no_query, now()).unwrap();
    assert_eq!(
        report["totals"],
        json!({
            "confirmed": 1, "provisional": 1, "inFlight": 1, "unjoined": 8,
        })
    );
    let confirmed = &report["attempts"][0];
    assert_eq!(confirmed["attemptId"], "abc");
    assert_eq!(confirmed["bucket"], "confirmed");
    assert_eq!(confirmed["outcome"], "accepted");
    assert_eq!(confirmed["earlyStopAt"], STOPPED);
    assert_eq!(confirmed["handbackAt"], RETURNED);
    assert_eq!(report["attempts"][1]["bucket"], "in_flight");
    assert_eq!(report["attempts"][1]["handbackAt"], Value::Null);
    assert_eq!(report["attempts"][2]["bucket"], "provisional");
    assert_eq!(report["attempts"][2]["outcome"], "early_stop");
    assert_eq!(report["attempts"][2]["earlyStopAt"], STOPPED);
    let reasons: Vec<_> = report["unjoined"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| {
            (
                row["line"].as_u64().unwrap(),
                row["reason"].as_str().unwrap(),
            )
        })
        .collect();
    assert_eq!(
        reasons,
        [
            (2, "duplicate_dispatch"),
            (6, "conflicting_terminal"),
            (7, "missing_dispatch"),
            (8, "pre_launch_blocked"),
            (12, "unsupported_schema"),
            (13, "malformed"),
            (14, "malformed"),
            (16, "malformed"),
        ]
    );
}

#[test]
fn joins_by_host_and_run_then_thread_and_uses_wall_time_only_for_standalone() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pilot.jsonl");
    let mut exact = dispatch("exact");
    exact["child_run_id"] = json!("run-choice");
    exact["child_thread_id"] = json!("thread-fallback");
    let mut fallback = exact.clone();
    fallback["attempt_id"] = json!("fallback");
    fallback["child_run_id"] = json!("unknown");
    fallback["est_min"] = json!(6.0);
    let mut earliest = fallback.clone();
    earliest["attempt_id"] = json!("earliest");
    earliest["child_thread_id"] = json!("thread-no-first");
    earliest["est_min"] = Value::Null;
    let mut other_host_run = exact.clone();
    other_host_run["attempt_id"] = json!("other-host-run");
    other_host_run["host"] = json!("other-host");
    let mut other_host_return = handback("other-host-run", "accepted", RETURNED);
    other_host_return["host"] = json!("other-host");
    let mut standalone = dispatch("standalone");
    standalone["est_min"] = json!(8);
    let mut standalone_return = handback("standalone", "failed", RETURNED);
    standalone_return["failure_reason"] = json!("ci_fail");
    write_events(
        &path,
        &[
            exact,
            handback("exact", "accepted", RETURNED),
            fallback,
            handback("fallback", "accepted", RETURNED),
            earliest,
            handback("earliest", "accepted", RETURNED),
            other_host_run,
            other_host_return,
            standalone,
            standalone_return,
            dispatch("pending"),
        ],
    );

    let run = |id, thread, ordinal, started, duration| -> Vec<Value> {
        serde_json::from_value(json!([
            "runner",
            id,
            thread,
            ordinal,
            "completed",
            "actual",
            started,
            started + duration,
            duration,
        ]))
        .unwrap()
    };
    let params = BTreeMap::from([("days".into(), "2".into())]);
    let query = |start_ms| {
        let expected: DateTime<Utc> = "2026-12-02T00:00:00Z".parse().unwrap();
        assert_eq!(start_ms, expected.timestamp_millis());
        Some(QueryResult {
            asi_schema_version: 9,
            snapshot: "7".into(),
            columns: Vec::new(),
            rows: vec![
                run("run-choice", "thread-choice", 2, 100, 1000),
                run("run-later", "thread-fallback", 1, 900, 2000),
                run("run-earlier", "thread-fallback", 2, 10, 300),
                run("run-no-first-later", "thread-no-first", 2, 50, 100),
                run("run-no-first-earlier", "thread-no-first", 3, 12, 400),
            ],
            row_count: 5,
            truncated: false,
            elapsed_ms: 0,
            data_notice: String::new(),
        })
    };
    let report = report_at(Some(&path), &params, query, now()).unwrap();
    assert_eq!(report["asiSnapshot"], "7");
    assert_eq!(report["t3StoreAvailable"], true);
    let timing: Vec<_> = report["attempts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| json!([row["durationSource"], row["activeDurationMs"]]))
        .collect();
    assert_eq!(
        timing,
        [
            json!(["t3_run_id", 1000]),
            json!(["t3_thread_id", 2000]),
            json!(["t3_thread_id", 400]),
            json!([null, null]),
            json!(["wall_clock_ms", 3000]),
            json!([null, null]),
        ]
    );
    assert_eq!(
        report["byCohort"],
        json!([{
            "jobKind": "review", "tier": "sol", "confirmed": 5, "provisional": 0, "inFlight": 1,
            "outcomes": {"accepted": 4, "failed": 1}, "failureReasons": {"ci_fail": 1},
            "timedAttempts": 4, "medianActiveDurationMs": 1500.0, "medianEstMin": 4.0,
        }])
    );

    let unavailable = report_at(Some(&path), &params, |_| None, now()).unwrap();
    assert_eq!(unavailable["t3StoreAvailable"], false);
    assert_eq!(unavailable["asiSnapshot"], Value::Null);
    assert_eq!(unavailable["attempts"][0]["activeDurationMs"], Value::Null);
    assert_eq!(unavailable["attempts"][4]["activeDurationMs"], 3000);
}

#[test]
fn filters_dispatches_at_utc_midnight_and_diagnostics_by_event_time() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pilot.jsonl");
    let mut before = dispatch("before");
    before["ts_utc"] = json!("2026-12-02T23:59:59.999Z");
    let mut different_lane = dispatch("different-lane");
    different_lane["lane"] = json!("other");
    different_lane["child_run_id"] = json!("not-queried");
    let mut different_retry = dispatch("in");
    different_retry["attempt_n"] = json!(2);
    write_events(
        &path,
        &[
            before,
            dispatch("in"),
            different_retry,
            different_lane,
            handback("in", "accepted", RETURNED),
            handback("old-orphan", "blocked", "2026-12-02T23:59:59Z"),
            handback("new-orphan", "blocked", DISPATCHED),
        ],
    );
    let params = BTreeMap::from([
        ("days".into(), "2".into()),
        ("host".into(), "runner".into()),
        ("jobKind".into(), "review".into()),
        ("tier".into(), "sol".into()),
        ("lane".into(), "semon".into()),
        ("bucket".into(), "confirmed".into()),
    ]);
    let report = report_at(Some(&path), &params, no_query, now()).unwrap();
    assert_eq!(
        report["totals"],
        json!({
            "confirmed": 1, "provisional": 0, "inFlight": 0, "unjoined": 1,
        })
    );
    assert_eq!(report["attempts"][0]["attemptId"], "in");
    assert_eq!(report["unjoined"][0]["attemptId"], "new-orphan");
}

#[test]
fn missing_source_is_empty_and_unsafe_sources_are_refused() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pilot.jsonl");
    let missing = report_at(Some(&path), &BTreeMap::new(), no_query, now()).unwrap();
    assert_eq!(missing["available"], false);
    assert_eq!(missing["t3StoreAvailable"], false);
    assert_eq!(missing["asiSnapshot"], Value::Null);
    assert_eq!(missing["windowDays"], 30);
    assert_eq!(missing["attempts"], json!([]));
    assert_eq!(missing["unjoined"], json!([]));
    assert_eq!(missing["byCohort"], json!([]));
    assert_eq!(
        missing["totals"],
        json!({
            "confirmed": 0, "provisional": 0, "inFlight": 0, "unjoined": 0,
        })
    );

    fs::File::create(&path)
        .unwrap()
        .set_len(PILOT_EVENTS_MAX_BYTES + 1)
        .unwrap();
    assert!(report_at(Some(&path), &BTreeMap::new(), no_query, now()).is_err());
    assert!(report_at(Some(dir.path()), &BTreeMap::new(), no_query, now()).is_err());
    #[cfg(unix)]
    {
        fs::write(&path, "").unwrap();
        let link = dir.path().join("link");
        std::os::unix::fs::symlink(&path, &link).unwrap();
        assert!(report_at(Some(&link), &BTreeMap::new(), no_query, now()).is_err());
        fs::remove_file(path).unwrap();
        assert!(report_at(Some(&link), &BTreeMap::new(), no_query, now()).is_err());
    }
}

#[test]
fn rejects_invalid_query_params_before_reading_sources() {
    for (name, value) in [
        ("days", "0"),
        ("days", "91"),
        ("days", "1.5"),
        ("days", "+2"),
        ("host", ""),
        ("tier", "\0"),
        ("bucket", "inFlight"),
        ("unknown", "yes"),
    ] {
        let params = BTreeMap::from([(name.into(), value.into())]);
        let error = report_at(None, &params, no_query, now()).unwrap_err();
        assert_eq!(error["error"]["code"], "invalid_argument", "{name}={value}");
    }
    for days in ["1", "90"] {
        let params = BTreeMap::from([("days".into(), days.into())]);
        assert!(report_at(None, &params, no_query, now()).is_ok());
    }
}

#[test]
fn pilot_cache_reuses_parsed_events_and_evicts_a_changed_or_missing_file() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("pilot-events.jsonl");
    let events = PilotEvents::new(Some(path.clone()));
    fs::write(&path, dispatch("first").to_string()).unwrap();
    let first = events.load().unwrap().unwrap();
    assert!(Arc::ptr_eq(&first, &events.load().unwrap().unwrap()));

    let replacement = dir.path().join("replacement");
    fs::write(&replacement, dispatch("second").to_string()).unwrap();
    fs::rename(&replacement, &path).unwrap();
    let second = events.load().unwrap().unwrap();
    assert!(!Arc::ptr_eq(&first, &second));
    assert_eq!(second.attempts[0].attempt_id, "second");

    fs::remove_file(&path).unwrap();
    assert!(events.load().unwrap().is_none());
    assert!(events.cached.lock().unwrap().is_none());

    #[cfg(unix)]
    {
        fs::write(&path, dispatch("third").to_string()).unwrap();
        assert!(events.load().unwrap().is_some());
        fs::rename(&path, &replacement).unwrap();
        std::os::unix::fs::symlink(replacement, &path).unwrap();
        assert!(events.load().is_err());
        assert!(events.cached.lock().unwrap().is_none());
    }
}
