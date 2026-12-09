use bush_search::{
    query::{
        SearchRequest, SearchScope, compile_query, query_status, record_query_stat,
        replace_aliases, search,
    },
    schema::{self, Corpus, Cursor, Document},
};
use rusqlite::Connection;

fn document<'a>(key: &'a str, text: &'a str, at: i64) -> Document<'a> {
    Document {
        source_key: key,
        kind: "assistant",
        thread: Some("thread-fixture"),
        repo: Some("fixture/repo"),
        path_or_link: "codex/sessions/rollout-fixture.jsonl",
        authored_at_ms: Some(at),
        text,
    }
}

fn cursor<'a>(source: &'a str, host: &'a str, corpus: Corpus, at: i64) -> Cursor<'a> {
    Cursor {
        source_id: source,
        host,
        source_kind: if corpus == Corpus::Fleet {
            "transcript"
        } else {
            "owner_log"
        },
        corpus,
        received_cursor: Some("generation:20"),
        received_at_ms: Some(at + 1000),
        indexed_cursor: Some("generation:10"),
        indexed_at_ms: Some(at),
        state: if corpus == Corpus::Fleet {
            "pending"
        } else {
            "ready"
        },
    }
}

#[test]
fn owner_mutations_leave_fleet_results_and_statistics_identical() {
    let mut db = Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
    let fleet = cursor("fleet-source", "shared-host", Corpus::Fleet, 100);
    let owner = cursor("hidden-source", "shared-host", Corpus::OwnerLog, 900);
    let hidden = cursor("hidden-host-source", "hidden-host", Corpus::OwnerLog, 50);
    schema::apply_batch(
        &mut db,
        &fleet,
        &[
            document("fleet-a", "rare common common singular", 10),
            document("fleet-b", "rare common with another length", 20),
            document("fleet-c", "common text with a much longer document", 30),
        ],
        &[],
    )
    .unwrap();
    replace_aliases(&mut db, &[("unusual", "rare")]).unwrap();
    for (scope, zeros) in [(SearchScope::Fleet, 2), (SearchScope::FleetAndOwnerLog, 7)] {
        for _ in 0..zeros {
            record_query_stat(&mut db, scope, 0, 1, true).unwrap();
        }
        record_query_stat(&mut db, scope, 0, 1, false).unwrap();
    }
    let requests = [
        SearchRequest {
            query: "unusual",
            ..Default::default()
        },
        SearchRequest {
            query: "singular",
            ..Default::default()
        },
        SearchRequest {
            query: "common",
            host: Some("shared-host"),
            kind: Some("assistant"),
            thread: Some("thread-fixture"),
            repo: Some("fixture/repo"),
            since: Some(20),
            ..Default::default()
        },
        SearchRequest {
            query: "common",
            limit: Some(1),
            ..Default::default()
        },
        SearchRequest {
            query: "hiddenonly",
            ..Default::default()
        },
    ];
    let snapshot = |db: &Connection| {
        requests
            .iter()
            .map(|request| {
                let response = search(db, request).unwrap();
                // Include the float bit patterns so even a signed-zero change fails.
                let scores = response
                    .hits
                    .iter()
                    .map(|hit| hit.score.to_bits())
                    .collect::<Vec<_>>();
                (response, scores)
            })
            .collect::<Vec<_>>()
    };
    let before = snapshot(&db);
    assert_eq!(
        before.iter().map(|row| row.0.total).collect::<Vec<_>>(),
        [2, 1, 2, 3, 0]
    );
    assert_eq!(before[3].0.hits.len(), 1);
    assert_eq!(before[0].0.index_as_of["shared-host"], Some(100));
    let status_before = query_status(&db, SearchScope::Fleet).unwrap();
    assert_eq!(status_before.zero_results, 2);
    assert_eq!(status_before.hosts["shared-host"].lag_secs, Some(1));

    for iteration in 0..2 {
        let filler = " filler".repeat(150 * iteration);
        schema::apply_batch(
            &mut db,
            &owner,
            &[document(
                "owner-a",
                &format!("rare common hiddenonly{filler}"),
                40,
            )],
            &[],
        )
        .unwrap();
        schema::apply_batch(
            &mut db,
            &hidden,
            &[document("owner-b", &format!("secret{filler}"), 0)],
            &[],
        )
        .unwrap();
        assert_eq!(snapshot(&db), before);
        assert_eq!(
            query_status(&db, SearchScope::Fleet).unwrap(),
            status_before
        );
        let union = search(
            &db,
            &SearchRequest {
                query: "hiddenonly",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(union.total, 1);
        assert_eq!(union.hits[0].host, "shared-host");
        assert_eq!(union.index_as_of["shared-host"], Some(100));
        assert_eq!(union.index_as_of["hidden-host"], Some(50));
        let union_status = query_status(&db, SearchScope::FleetAndOwnerLog).unwrap();
        assert_eq!(union_status.hosts["shared-host"].sources.len(), 2);
        assert_eq!(union_status.zero_results, 7);
    }
    schema::apply_batch(&mut db, &owner, &[], &["owner-a"]).unwrap();
    schema::apply_batch(&mut db, &hidden, &[], &["owner-b"]).unwrap();
    assert_eq!(snapshot(&db), before);
    assert_eq!(
        query_status(&db, SearchScope::Fleet).unwrap(),
        status_before
    );
}

#[test]
fn compilation_uses_plain_unicode_terms_and_expands_the_longest_alias_once() {
    let mut db = Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
    assert_eq!(
        compile_query(&db, r#"café OR (文)* NEAR(a, b) path_name"#).unwrap(),
        r#""cafe"* AND "or"* AND "文"* AND "near"* AND "a"* AND "b"* AND "path"* AND "name"*"#,
    );
    for query in ["", " \"-+*", &"文".repeat(513)] {
        assert!(compile_query(&db, query).is_err());
    }
    replace_aliases(
        &mut db,
        &[
            ("red", "plain"),
            ("red fox", "swift animal"),
            ("swift animal", "another"),
        ],
    )
    .unwrap();
    assert_eq!(
        compile_query(&db, "red fox").unwrap(),
        r#"("red fox"* OR "swift animal"*)"#,
    );
    for limit in [0, 51] {
        assert!(
            search(
                &db,
                &SearchRequest {
                    query: "test",
                    limit: Some(limit),
                    ..Default::default()
                }
            )
            .is_err()
        );
    }
}

#[test]
fn moving_a_document_between_corpora_replaces_its_fts_row() {
    let mut db = Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
    let fleet = cursor("fixture", "shared-host", Corpus::Fleet, 10);
    let owner = cursor("fixture", "shared-host", Corpus::OwnerLog, 20);
    schema::apply_batch(&mut db, &fleet, &[document("key", "visible", 10)], &[]).unwrap();
    let request = SearchRequest {
        query: "visible",
        ..Default::default()
    };
    let id = search(&db, &request).unwrap().hits[0].id;
    schema::apply_batch(&mut db, &owner, &[document("key", "hidden", 20)], &[]).unwrap();
    assert_eq!(search(&db, &request).unwrap().total, 0);
    assert_eq!(
        search(
            &db,
            &SearchRequest {
                query: "hidden",
                scope: SearchScope::FleetAndOwnerLog,
                ..Default::default()
            }
        )
        .unwrap()
        .hits[0]
            .id,
        id
    );
}

#[test]
fn query_stats_roll_up_by_scope_and_expire() {
    let mut db = Connection::open_in_memory().unwrap();
    schema::initialize(&mut db).unwrap();
    let fleet = SearchScope::Fleet;
    let union = SearchScope::FleetAndOwnerLog;
    let hour = 3_600_000;
    record_query_stat(&mut db, fleet, 0, 10, true).unwrap();
    record_query_stat(&mut db, fleet, hour, 20, true).unwrap();
    record_query_stat(&mut db, union, 0, 10, true).unwrap();
    record_query_stat(&mut db, fleet, 14 * 24 * hour + hour, 30, false).unwrap();
    assert_eq!(query_status(&db, fleet).unwrap().zero_results, 1);
    assert_eq!(query_status(&db, union).unwrap().zero_results, 0);
}
