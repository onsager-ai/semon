use std::{
    collections::BTreeMap,
    fs::{self, OpenOptions},
    io::Write,
    path::{Path, PathBuf},
    sync::mpsc,
    time::Duration,
};

use semon_asi::{Store, Versions, project, publish_cycle};
use serde_json::json;

use super::*;
use crate::origin_projection::{InventoryWalks, SqliteAnalyticsInput};

const NAMESPACE: &str = "fixture";
const BUDGET: InputBudget = InputBudget {
    max_sessions: 1,
    max_steps: 1,
};

struct Fixture {
    root: PathBuf,
    options: Options,
}

impl Fixture {
    fn new(name: &str) -> Self {
        let root = std::env::temp_dir().join(format!("semon-p4-{}-{name}", std::process::id()));
        fs::create_dir(&root).unwrap();
        let dir = &root;
        let options = Options {
            claude_home: dir.join("claude"),
            claude_json: dir.join("claude.json"),
            codex_home: dir.join("codex"),
            copilot_home: dir.join("copilot"),
            cache: dir.join("state/index.json"),
            proc_root: dir.join("proc"),
            annotations: dir.join("annotations"),
            all: true,
            ..Options::default()
        };
        // Runtime data is irrelevant even when present. An empty ordinary
        // home still lets the legacy oracle publish its native rows.
        fs::create_dir_all(&options.proc_root).unwrap();
        Self { root, options }
    }

    fn seed(&self, id: &str) -> PathBuf {
        let path = self
            .options
            .claude_home
            .join(format!("projects/-work-fixture/{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(
            &path,
            format!(
                "{}\n",
                json!({
                    "type":"user", "uuid":format!("{id}-prompt"), "sessionId":id,
                    "timestamp":"2026-11-24T00:00:00Z",
                    "message":{"role":"user","content":"PRIVATE-P4-FIXTURE"}
                })
            ),
        )
        .unwrap();
        append(&path, id, 1);
        path
    }

    fn seed_codex(&self, id: &str, parent: Option<&str>, cache_write: u64) {
        self.seed_codex_with_context(id, parent, cache_write, "/work/synthetic", None);
    }

    fn seed_codex_with_context(
        &self,
        id: &str,
        parent: Option<&str>,
        cache_write: u64,
        cwd: &str,
        branch: Option<&str>,
    ) {
        let path = self
            .options
            .codex_home
            .join(format!("sessions/rollout-{id}.jsonl"));
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        let records = [
            json!({"type":"session_meta", "timestamp":"2026-11-24T00:00:00Z", "payload":{
                "id":id, "cwd":cwd, "originator":"codex_exec",
                "git":branch.map(|branch| json!({"branch":branch})),
                "thread_source":if parent.is_some() { "subagent" } else { "user" },
                "parent_thread_id":parent, "agent_path":parent.map(|_| "root/worker")
            }}),
            json!({"type":"turn_context", "timestamp":"2026-11-24T00:00:01Z", "payload":{"model":"gpt-6-sol"}}),
            json!({"type":"token_usage_record", "timestamp":"2026-11-24T00:01:00Z", "payload":{
                "thread_id":id, "session_id":"session", "turn_id":"turn", "response_id":"response",
                "usage":{"input_tokens":7,"output_tokens":0,"total_tokens":7,"cached_input_tokens":0,
                         "cache_write_input_tokens":cache_write,"reasoning_output_tokens":0}
            }}),
        ];
        let mut file = fs::File::create(path).unwrap();
        for record in records {
            writeln!(file, "{record}").unwrap();
        }
    }

    fn admit(&self) {
        admit_warehouse(&self.options, || false).unwrap();
    }

    fn open(&self) -> WarehouseAnalyticsInput {
        WarehouseAnalyticsInput::open(&self.options, NAMESPACE).unwrap()
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.root);
    }
}

#[test]
fn unchanged_admission_skips_index_payloads_archive_and_sqlite_writes() {
    let fixture = Fixture::new("idle-admission");
    let path = fixture.seed("unchanged");
    fixture.seed_codex("unchanged", None, 0);
    fixture.admit();
    let archive =
        crate::archive::Archive::new(crate::archive::standalone_dir(&fixture.options.cache));
    assert!(!archive.chains(path.to_str().unwrap()).unwrap().is_empty());

    let index = events::EventCache::path(&fixture.options.cache);
    let db = Connection::open(&index).unwrap();
    db.execute_batch(
        "PRAGMA wal_autocheckpoint=0;
         INSERT INTO meta(key,value) VALUES('test_idle_admission','1');",
    )
    .unwrap();
    let wal = index.with_extension("sqlite3-wal");
    let stamp = |path: &Path| {
        let metadata = fs::metadata(path).unwrap();
        (metadata.len(), metadata.modified().unwrap())
    };
    let before = (stamp(&index), stamp(&wal));
    let reads = events::FILE_READS.get();
    let verified = crate::archive::VERIFIED_BYTES.get();
    store::BEFORE_STORAGE_INIT.with(|hook| {
        *hook.borrow_mut() = Some(Box::new(|| panic!("idle admission opened a writer")));
    });
    fixture.admit();
    assert!(store::BEFORE_STORAGE_INIT.take().is_some());
    assert_eq!(events::FILE_READS.get(), reads);
    assert_eq!(crate::archive::VERIFIED_BYTES.get(), verified);
    assert_eq!((stamp(&index), stamp(&wal)), before);
}

#[test]
fn admission_updates_new_changed_and_sidecar_sources() {
    let fixture = Fixture::new("changed-admission");
    let path = fixture.seed("changed");
    let child = path
        .parent()
        .unwrap()
        .join("changed/subagents/agent-child.jsonl");
    fs::create_dir_all(child.parent().unwrap()).unwrap();
    fs::write(&child, []).unwrap();
    append(&child, "child", 2);
    let sidecar = child.with_extension("meta.json");
    fs::write(&sidecar, r#"{"worktreePath":"/before"}"#).unwrap();
    fixture.admit();
    let db = Connection::open_with_flags(
        events::EventCache::path(&fixture.options.cache),
        OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let child_cwd = || {
        db.query_row(
            "SELECT a.cwd FROM dim_session d
             JOIN maintenance_cursor c USING(source)
             JOIN fact_agent_observation a ON a.source=d.source AND a.revision=c.sidecar_revision
             WHERE d.harness='claude' AND d.native_id='child' AND a.present",
            [],
            |row| row.get::<_, String>(0),
        )
        .unwrap()
    };
    assert_eq!(child_cwd(), "/before");

    append(&path, "changed", 3);
    fixture.seed("added");
    fs::write(&sidecar, r#"{"worktreePath":"/changed/sidecar"}"#).unwrap();
    fixture.admit();
    let sessions = drain(&mut fixture.open());
    assert_eq!(sessions.len(), 3);
    assert_eq!(sessions["fixture/claude/changed"].steps.len(), 2);
    assert_eq!(sessions["fixture/claude/added"].steps.len(), 1);
    assert_eq!(child_cwd(), "/changed/sidecar");
}

#[cfg(unix)]
#[test]
fn warehouse_snapshot_waits_for_facts_authority_publication() {
    use crate::facts::source_authority::{CurrentSources, Identity, publish};

    let mut fixture = Fixture::new("facts-publication");
    let path = fixture.root.join("facts.json");
    let mut facts = crate::Facts {
        version: crate::FACTS_VERSION,
        hostname: "before".into(),
        ..crate::Facts::default()
    };
    crate::write_facts(&path, &facts).unwrap();
    fixture.options.facts = Some(path.clone());
    fixture.admit();

    let options = &fixture.options;
    let lock = crate::source_change::SourceLock::acquire(options, "facts", true).unwrap();
    facts.hostname = "after".into();
    // Pause the standard publication between the atomic JSON replacement and
    // authority update, where a reader without the facts fence would fail.
    let pending = crate::save_json_file(&path, &facts).unwrap();
    let identity = Identity::of(&pending.metadata().unwrap()).unwrap();
    assert!(CurrentSources::open(&path).is_err());
    let (started, start) = mpsc::channel();
    let (observed, observation) = mpsc::channel();
    std::thread::scope(|scope| {
        scope.spawn(move || {
            started.send(()).unwrap();
            let result = WarehouseAnalyticsInput::open(options, NAMESPACE).map(|input| {
                let MachineFacts::Recorded(facts) = input.machine else {
                    panic!("fixture has recorded facts");
                };
                facts.hostname
            });
            observed.send(result).unwrap();
        });
        let started = start.recv_timeout(Duration::from_secs(20));
        let early = observation.recv_timeout(Duration::from_millis(500));
        let published = publish(&path, &facts, &identity);
        drop(lock);
        started.unwrap();
        published.unwrap();
        assert!(
            matches!(early, Err(mpsc::RecvTimeoutError::Timeout)),
            "{early:?}"
        );
        assert_eq!(
            observation
                .recv_timeout(Duration::from_secs(20))
                .unwrap()
                .unwrap(),
            facts.hostname
        );
    });
}

fn append(path: &Path, id: &str, index: u32) {
    let native_id = format!("{id}-{index}");
    let mut file = OpenOptions::new().append(true).open(path).unwrap();
    writeln!(
        file,
        "{}",
        json!({
            "type":"assistant", "uuid":native_id, "sessionId":id,
            "timestamp":format!("2026-11-24T00:{index:02}:00Z"),
            "message":{"id":native_id,"role":"assistant","model":"claude-sonnet-4-5",
                       "content":[{"type":"text","text":"PRIVATE-P4-FIXTURE"}],
                       "usage":{"input_tokens":10,"output_tokens":5}}
        })
    )
    .unwrap();
}

const MOVED_CODEX_ID: &str = "01a238f0-3f07-7432-af4e-5b049352275f";
const MOVED_CODEX_UID: &str = "fixture/codex/01a238f0-3f07-7432-af4e-5b049352275f";

fn codex_move_paths(fixture: &Fixture) -> (PathBuf, PathBuf) {
    fixture.seed_codex(MOVED_CODEX_ID, None, 0);
    let filename = format!("rollout-{MOVED_CODEX_ID}.jsonl");
    let live = fixture.options.codex_home.join("sessions").join(&filename);
    let archive = fixture.options.codex_home.join("archived_sessions");
    fs::create_dir(&archive).unwrap();
    (live, archive.join(filename))
}

fn index_codex_move_duplicates(fixture: &Fixture, live: &Path, archive: &Path) -> (i64, i64) {
    // Index the archive first to reproduce the lower source ID observed after
    // rebuild. Two present paths must be admitted as separate sources.
    fs::rename(live, archive).unwrap();
    fixture.admit();
    fs::hard_link(archive, live).unwrap();
    fixture.admit();
    let (archive_source, live_source) = fixture
        .open()
        .connection
        .query_row(
            "SELECT archived.source,live.source
             FROM warehouse_current archived CROSS JOIN warehouse_current live
             JOIN files a ON a.path=archived.path JOIN files l ON l.path=live.path
             JOIN dim_session ad ON ad.source=archived.source
             JOIN dim_session ld ON ld.source=live.source
             WHERE archived.path=?1 AND live.path=?2 AND a.dev=l.dev AND a.ino=l.ino
               AND ad.last_ts IS ld.last_ts",
            params![archive.to_str(), live.to_str()],
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .unwrap();
    assert!(archive_source < live_source);
    let tied = fixture.open().inventory(None, i64::MAX, 2).unwrap();
    assert_eq!(tied.len(), 1);
    assert_eq!(tied[0].source, live_source);
    (archive_source, live_source)
}

fn legacy_codex_move(fixture: &Fixture) -> (PathBuf, i64, i64) {
    let (live, archive) = codex_move_paths(fixture);
    let (archive_source, live_source) = index_codex_move_duplicates(fixture, &live, &archive);
    fs::remove_file(live).unwrap();
    let mut file = OpenOptions::new().append(true).open(&archive).unwrap();
    writeln!(
        file,
        "{}",
        json!({"type":"turn_context", "timestamp":"2026-11-24T00:02:00Z", "payload":{"model":"gpt-6-sol"}})
    )
    .unwrap();
    fixture.admit();
    (archive, archive_source, live_source)
}

#[test]
#[cfg(unix)]
fn warehouse_only_admission_reuses_a_moved_codex_source() {
    let fixture = Fixture::new("warehouse-codex-relocation");
    let (live, archive) = codex_move_paths(&fixture);
    fixture.admit();
    let mut input = fixture.open();
    let original = input.through;
    let initial = input.read_admitted(None, BUDGET).unwrap();
    drop(input);

    fs::rename(&live, &archive).unwrap();
    fixture.admit();
    let mut input = fixture.open();
    let batch = input
        .read_admitted(Some(&initial.checkpoint), BUDGET)
        .unwrap();
    assert_eq!(input.through, original);
    assert_eq!(batch.reconciliation, Reconciliation::Incremental);
    assert!(matches!(
        batch.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
            if session.session_uid == MOVED_CODEX_UID
                && session.source_witness.sources[0].local_path == archive.to_str().unwrap()
    ));
}

#[test]
fn inventory_publishes_a_moved_codex_session_once_and_resumes_its_descending_cursor() {
    let fixture = Fixture::new("warehouse-moved-codex-inventory");
    let (archive, archive_source, _) = legacy_codex_move(&fixture);
    let newest = fixture.seed("newest");
    append(&newest, "newest", 3);
    fixture.admit();
    let mut input = fixture.open();
    let sessions = drain(&mut input);
    let moved = &sessions[MOVED_CODEX_UID];
    assert_eq!(
        moved.source_witness.sources[0].local_path,
        archive.to_str().unwrap()
    );
    assert_eq!(project(moved).unwrap().tables["dim_session"].len(), 1);
    assert_eq!(sessions.len(), 2);

    let versions = input.versions().targets;
    let mut single = Store::open(&fixture.root.join("single")).unwrap();
    assert!(
        publish_cycle(
            &mut single,
            &mut input,
            NAMESPACE,
            versions.clone(),
            InputBudget::default()
        )
        .unwrap()
        .complete
    );
    assert_eq!(single.live_map().len(), 2);
    assert!(single.live_map().contains_key(MOVED_CODEX_UID));

    let mut paged = Store::open(&fixture.root.join("paged")).unwrap();
    assert!(
        !publish_cycle(&mut paged, &mut input, NAMESPACE, versions.clone(), BUDGET)
            .unwrap()
            .complete
    );
    let ceiling = input.through;
    let checkpoint = &paged.manifest().checkpoints[NAMESPACE];
    assert!(matches!(
        decode_checkpoint(checkpoint).unwrap().cursor,
        Cursor::Inventory { snapshot, through, after, .. }
            if snapshot == input.revision
                && through == format!("warehouse-source-desc/{ceiling:020}/~")
                && after == format!("warehouse-source-desc/{ceiling:020}/{:020}", i64::MAX - ceiling)
    ));
    assert!(!paged.live_map().contains_key(MOVED_CODEX_UID));
    drop(input);
    let mut resumed = WarehouseAnalyticsInput::open_resume_for(
        &fixture.options,
        NAMESPACE,
        "local",
        Some(checkpoint),
    )
    .unwrap()
    .unwrap();
    assert_eq!(
        resumed.inventory(Some(ceiling), ceiling, 2).unwrap()[0].source,
        archive_source
    );
    assert!(
        publish_cycle(&mut paged, &mut resumed, NAMESPACE, versions, BUDGET)
            .unwrap()
            .complete
    );
    assert_eq!(paged.live_map().len(), 2);
    assert!(paged.live_map().contains_key(MOVED_CODEX_UID));
}

#[test]
fn delta_maps_both_moved_codex_sources_and_a_loser_only_change_to_one_owner() {
    let fixture = Fixture::new("warehouse-moved-codex-delta");
    fixture.admit();
    let mut store = Store::open(&fixture.root.join("warehouse-analytics")).unwrap();
    let mut input = fixture.open();
    let versions = input.versions().targets;
    assert!(
        publish_cycle(&mut store, &mut input, NAMESPACE, versions.clone(), BUDGET)
            .unwrap()
            .complete
    );
    drop(input);

    let (archive, archive_source, live_source) = legacy_codex_move(&fixture);
    let mut input = fixture.open();
    let changed = input
        .read_admitted(Some(&store.manifest().checkpoints[NAMESPACE]), BUDGET)
        .unwrap();
    assert!(changed.complete);
    assert_eq!(changed.reconciliation, Reconciliation::Incremental);
    assert!(matches!(
        changed.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
            if session.session_uid == MOVED_CODEX_UID
                && session.source_witness.sources[0].local_path == archive.to_str().unwrap()
    ));
    assert!(
        publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            versions.clone(),
            InputBudget::default()
        )
        .unwrap()
        .complete
    );
    let revision = input.revision + 1;
    drop(input);

    // Record an amendment to the old path alone, with the archive's prefix
    // outside the delta range. The old source must resolve to the archive.
    let connection = Connection::open(crate::analytics_index_path(&fixture.options.cache)).unwrap();
    connection
        .execute(
            "INSERT OR REPLACE INTO meta VALUES('warehouse_analytics_revision',?1),(?2,?3)",
            params![
                revision.to_string(),
                format!("warehouse_analytics_change/{revision:020}"),
                live_source.to_string()
            ],
        )
        .unwrap();
    let mut input = fixture.open();
    let owners = input
        .delta(revision - 1, revision, None, &BTreeSet::new(), 2)
        .unwrap();
    assert_eq!(owners.len(), 1);
    assert_eq!(owners[0].source, archive_source);
    assert!(
        publish_cycle(&mut store, &mut input, NAMESPACE, versions, BUDGET)
            .unwrap()
            .complete
    );
    assert_eq!(store.live_map().len(), 1);
    assert!(store.live_map().contains_key(MOVED_CODEX_UID));
}

#[test]
fn inventory_and_delta_project_one_codex_session_when_the_higher_source_path_vanishes() {
    let fixture = Fixture::new("warehouse-moved-codex-tied");
    fixture.admit();
    let initial = fixture.open().read_admitted(None, BUDGET).unwrap();
    assert!(initial.complete);

    let (live, archive) = codex_move_paths(&fixture);
    index_codex_move_duplicates(&fixture, &live, &archive);
    fs::remove_file(&live).unwrap();

    // Keep both indexed rows. The tie selects the higher source, whose path
    // has vanished, and projection uses its committed ledger and facts.
    let mut input = fixture.open();
    for checkpoint in [None, Some(initial.checkpoint.as_str())] {
        let batch = input.read_admitted(checkpoint, BUDGET).unwrap();
        assert!(batch.complete);
        assert!(matches!(
            batch.changes.as_slice(),
            [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
                if session.session_uid == MOVED_CODEX_UID
                    && session.source_witness.sources[0].local_path == live.to_str().unwrap()
        ));
        assert_eq!(
            batch.reconciliation == Reconciliation::Incremental,
            checkpoint.is_some()
        );
    }
}

#[test]
fn inventory_resumes_from_a_literal_checkpoint() {
    let fixture = Fixture::new("warehouse-literal-inventory-checkpoint");
    fixture.seed("older");
    fixture.admit();
    fixture.seed("newer");
    fixture.admit();

    let input = fixture.open();
    let versions = input.versions();
    // The literal cursor binds to this fixture's Index, independently of the encoder.
    let checkpoint = format!(
        r#"{{"namespace":"fixture","incarnation":"{incarnation}","cache_receipts":"{receipts}",
             "warehouse_versions":{{"schema":{schema},"targets":{{"transform":{transform},"rules":{rules}}}}},
             "cursor":{{"phase":"inventory","snapshot":{snapshot},"through":"warehouse-source-desc/{ceiling:020}/~",
                        "after":"warehouse-source-desc/{ceiling:020}/{position:020}"}}}}"#,
        incarnation = input.incarnation,
        receipts = input.cache_unknown.fingerprint(),
        schema = versions.schema,
        transform = versions.targets.transform,
        rules = versions.targets.rules,
        snapshot = input.revision,
        ceiling = input.through,
        position = i64::MAX - input.through,
    );
    drop(input);

    let mut resumed = WarehouseAnalyticsInput::open_resume_for(
        &fixture.options,
        NAMESPACE,
        "local",
        Some(&checkpoint),
    )
    .unwrap()
    .unwrap();
    let batch = resumed.read_admitted(Some(&checkpoint), BUDGET).unwrap();
    assert!(batch.complete);
    assert!(matches!(
        batch.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
            if session.session.native_session_id == "older"
    ));
}

#[test]
fn bounded_inventory_keeps_its_cursor_and_ceiling_when_the_index_advances() {
    let fixture = Fixture::new("bounded-index-advances");
    let first = fixture.seed("first");
    fixture.admit();
    fixture.seed("second");
    fixture.admit();
    let mut input = fixture.open().with_bounded_drain(true);
    let opening_revision = input.revision;
    let opening_ceiling = input.through;
    let partial = input.read_admitted(None, BUDGET).unwrap();
    assert!(!partial.complete);
    assert!(matches!(&partial.changes[..], [
        SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)
    ] if session.session.native_session_id == "second"));
    drop(input);

    append(&first, "first", 2);
    fixture.seed("third");
    fixture.admit();
    let mut resumed = fixture.open().with_bounded_drain(true);
    assert!(resumed.revision > opening_revision);
    assert!(resumed.through > opening_ceiling);
    let final_batch = resumed
        .read_admitted(Some(&partial.checkpoint), BUDGET)
        .unwrap();
    assert!(!final_batch.complete);
    // The changed owner now sorts before the saved activity cursor and is
    // picked up by the delta after the pinned inventory completes.
    assert!(final_batch.changes.is_empty());
    assert!(matches!(
        &final_batch.reconciliation,
        Reconciliation::ReplaceNamespace { session_uids }
            if session_uids.contains(&session_uid(NAMESPACE, &("claude".into(), "third".into())))
    ));
    assert!(matches!(
        decode_checkpoint(&final_batch.checkpoint).unwrap().cursor,
        Cursor::Incremental { after } if after == opening_revision
    ));
    let next = drain(&mut resumed);
    assert_eq!(next.len(), 3);
    assert_eq!(
        next[&session_uid(NAMESPACE, &("claude".into(), "first".into()))]
            .steps
            .len(),
        2
    );
}

#[test]
fn incremental_delta_resumes_across_snapshots_and_preserves_unaffected_sessions() {
    let fixture = Fixture::new("incremental-resume");
    let first = fixture.seed("first");
    fixture.admit();
    let second = fixture.seed("second");
    fixture.seed("historical");
    fixture.admit();
    let mut store = Store::open(&fixture.root.join("warehouse-analytics")).unwrap();
    let mut input = fixture.open();
    let base = input.revision;
    let versions = input.versions().targets;
    let initial = publish_cycle(
        &mut store,
        &mut input,
        NAMESPACE,
        versions,
        InputBudget::default(),
    )
    .unwrap();
    assert!(initial.complete);
    assert!(initial.committed_batch);
    let idle = input
        .read_admitted(Some(&store.manifest().checkpoints[NAMESPACE]), BUDGET)
        .unwrap();
    assert!(idle.complete);
    assert!(idle.changes.is_empty());
    assert_eq!(idle.reconciliation, Reconciliation::Incremental);
    assert_eq!(idle.checkpoint, store.manifest().checkpoints[NAMESPACE]);
    drop(input);

    let original = store.live_map().clone();
    let publish = |store: &mut Store, input: &mut WarehouseAnalyticsInput| {
        let versions = input.versions().targets;
        publish_cycle(store, input, NAMESPACE, versions, BUDGET).unwrap()
    };
    let idle = publish(&mut store, &mut fixture.open());
    assert_eq!(idle.generation, initial.generation);
    assert!(idle.complete);
    assert!(!idle.committed_batch);

    append(&first, "first", 3);
    append(&second, "second", 2);
    fixture.seed_codex("fresh", None, 0);
    fixture.admit();
    let mut input = fixture.open();
    let endpoint = input.revision;
    assert!(endpoint > base);
    let partial = publish(&mut store, &mut input);
    assert!(!partial.complete);
    drop(input);
    let first_uid = "fixture/claude/first";
    let second_uid = "fixture/claude/second";
    let historical_uid = "fixture/claude/historical";
    let fresh_uid = "fixture/codex/fresh";
    assert_ne!(store.live_map()[first_uid], original[first_uid]);
    assert_eq!(store.live_map()[second_uid], original[second_uid]);
    assert_eq!(store.live_map()[historical_uid], original[historical_uid]);
    assert!(matches!(
        decode_checkpoint(&store.manifest().checkpoints[NAMESPACE]).unwrap().cursor,
        Cursor::WarehouseDelta { base: saved, through, .. } if saved == base && through == endpoint
    ));

    // A second append to an already visited source is beyond this endpoint.
    append(&first, "first", 4);
    fixture.admit();
    let resume = |store: &Store| {
        WarehouseAnalyticsInput::open_resume_for(
            &fixture.options,
            NAMESPACE,
            "local",
            Some(&store.manifest().checkpoints[NAMESPACE]),
        )
        .unwrap()
        .unwrap()
    };
    let mut input = resume(&store);
    assert!(!publish(&mut store, &mut input).complete);
    assert_ne!(store.live_map()[second_uid], original[second_uid]);
    assert_eq!(store.live_map()[first_uid], partial.generation as i64);
    drop(input);
    let mut input = resume(&store);
    assert!(!publish(&mut store, &mut input).complete);
    drop(input);
    assert!(store.live_map().contains_key(fresh_uid));
    assert!(matches!(
        decode_checkpoint(&store.manifest().checkpoints[NAMESPACE]).unwrap().cursor,
        Cursor::Incremental { after } if after == endpoint
    ));

    let mut input = fixture.open();
    let batch = input
        .read_admitted(Some(&store.manifest().checkpoints[NAMESPACE]), BUDGET)
        .unwrap();
    assert!(batch.complete);
    assert!(matches!(
        batch.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
            if session.session_uid == first_uid && session.steps.len() == 3
    ));
    assert!(publish(&mut store, &mut input).complete);
    assert!(matches!(
        decode_checkpoint(&store.manifest().checkpoints[NAMESPACE]).unwrap().cursor,
        Cursor::Incremental { after } if after == input.revision
    ));
    assert_eq!(store.live_map().len(), 4);
    assert_eq!(store.live_map()[historical_uid], original[historical_uid]);
}

#[test]
fn invalid_checkpoint_or_transform_targets_restart_inventory() {
    let fixture = Fixture::new("incremental-guards");
    fixture.seed("older");
    fixture.admit();
    fixture.seed("newer");
    fixture.admit();
    let mut input = fixture.open();
    let initial = input.read_admitted(None, InputBudget::default()).unwrap();
    assert!(initial.complete);
    for (path, value) in [
        ("/namespace", json!("other")),
        ("/incarnation", json!("00000000000000000000000000000000")),
        ("/warehouse_versions/schema", json!(7)),
        ("/warehouse_versions/targets/rules", json!(0)),
        ("/warehouse_versions/targets/transform", json!(0)),
        ("/cursor/after", json!(input.revision + 1)),
    ] {
        let mut previous: serde_json::Value = serde_json::from_str(&initial.checkpoint).unwrap();
        *previous.pointer_mut(path).unwrap() = value;
        let batch = input
            .read_admitted(Some(&previous.to_string()), BUDGET)
            .unwrap();
        assert!(!batch.complete, "{path}");
        let checkpoint = decode_checkpoint(&batch.checkpoint).unwrap();
        assert!(
            matches!(checkpoint.cursor, Cursor::Inventory { .. }),
            "{path}"
        );
        assert_eq!(checkpoint.inventory_walks.fallbacks, 1, "{path}");
        assert!(checkpoint.inventory_walks.last_fallback_at_ms.is_some());
        assert!(
            matches!(
                batch.changes.as_slice(),
                [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
                    if session.session.native_session_id == "newer"
            ),
            "{path}"
        );
    }
}

#[test]
fn incremental_parent_admission_revisits_an_unchanged_codex_child() {
    let fixture = Fixture::new("incremental-parent");
    fixture.seed_codex("child", Some("parent"), 0);
    fixture.seed_codex("unrelated", None, 0);
    fixture.admit();
    let budget = InputBudget::default();
    let initial = fixture.open().read_admitted(None, budget).unwrap();
    assert!(initial.complete);
    fixture.seed_codex("parent", None, 0);
    let archive = fixture.options.codex_home.join("archived_sessions");
    fs::create_dir(&archive).unwrap();
    fs::hard_link(
        fixture
            .options
            .codex_home
            .join("sessions/rollout-parent.jsonl"),
        archive.join("rollout-parent.jsonl"),
    )
    .unwrap();
    fixture.admit();
    let batch = fixture
        .open()
        .read_admitted(Some(&initial.checkpoint), budget)
        .unwrap();
    assert!(batch.complete);
    let parents: BTreeMap<_, _> = batch
        .changes
        .into_iter()
        .filter_map(|change| match change {
            SessionChange::Admitted(session) => Some((
                session.session.native_session_id,
                session.session.parent_session_uid,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        parents,
        BTreeMap::from([
            ("child".into(), Some("fixture/codex/parent".into())),
            ("parent".into(), None),
        ])
    );
}

#[test]
fn codex_parent_resolves_with_duplicate_current_sources_and_after_lineage_merge() {
    let fixture = Fixture::new("codex-parent-duplicates-and-lineage");
    let (live, archive) = codex_move_paths(&fixture);
    let (archive_source, live_source) = index_codex_move_duplicates(&fixture, &live, &archive);
    fixture.seed_codex("child", Some(MOVED_CODEX_ID), 0);
    fixture.seed_codex("lineage-owner", None, 0);
    fixture.admit();

    let input = fixture.open();
    let owners = input.inventory(None, input.through, 4).unwrap();
    let child = owners
        .iter()
        .find(|owner| owner.native_id == "child")
        .unwrap();
    let lineage_owner = owners
        .iter()
        .find(|owner| owner.native_id == "lineage-owner")
        .unwrap()
        .source;
    assert_eq!(
        input.native_parent(child).unwrap().as_deref(),
        Some(MOVED_CODEX_ID)
    );
    drop(input);

    // Codex admission creates singleton groups. Set up the merged warehouse
    // state directly and keep both native parent paths current.
    let mut connection =
        Connection::open(crate::analytics_index_path(&fixture.options.cache)).unwrap();
    let tx = connection.transaction().unwrap();
    assert_eq!(
        tx.execute(
            "UPDATE lineage_member SET component=?1 WHERE source IN (?2,?3)",
            params![lineage_owner, archive_source, live_source],
        )
        .unwrap(),
        2
    );
    tx.execute(
        "DELETE FROM lineage_group WHERE id IN (?1,?2)",
        params![archive_source, live_source],
    )
    .unwrap();
    tx.execute(
        "UPDATE lineage_group SET weight=3,minimum=?2 WHERE id=?1",
        params![lineage_owner, archive_source],
    )
    .unwrap();
    tx.commit().unwrap();

    let input = fixture.open();
    assert_eq!(
        input.native_parent(child).unwrap().as_deref(),
        Some(MOVED_CODEX_ID)
    );
}

#[test]
fn incremental_sidecar_admission_keeps_the_prefix_and_revisits_its_owner() {
    let fixture = Fixture::new("incremental-sidecar");
    let parent = fixture.seed("parent");
    let child = parent
        .parent()
        .unwrap()
        .join("parent/subagents/agent-child.jsonl");
    fs::create_dir_all(child.parent().unwrap()).unwrap();
    fs::write(&child, []).unwrap();
    append(&child, "child", 2);
    fixture.admit();
    let prefix_revision = |input: &WarehouseAnalyticsInput| {
        input
            .connection
            .query_row("SELECT max(revision) FROM warehouse_prefix", [], |row| {
                row.get::<_, i64>(0)
            })
            .unwrap()
    };
    let mut input = fixture.open();
    let prefix = prefix_revision(&input);
    let initial = input.read_admitted(None, InputBudget::default()).unwrap();
    drop(input);
    fs::write(
        child.with_extension("meta.json"),
        json!({"gitBranch":"extra"}).to_string(),
    )
    .unwrap();
    fixture.admit();

    let mut input = fixture.open();
    assert_eq!(prefix_revision(&input), prefix);
    let batch = input
        .read_admitted(Some(&initial.checkpoint), BUDGET)
        .unwrap();
    assert!(batch.complete);
    assert_eq!(batch.reconciliation, Reconciliation::Incremental);
    assert_ne!(batch.checkpoint, initial.checkpoint);
    assert!(matches!(
        batch.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
            if session.session_uid == "fixture/claude/child"
    ));
}

#[test]
fn missing_and_uninitialized_indexes_cannot_resume_a_saved_inventory() {
    let fixture = Fixture::new("bounded-cold-index");
    fixture.seed("first");
    fixture.seed("second");
    fixture.admit();
    let partial = fixture.open().read_admitted(None, BUDGET).unwrap();
    assert!(!partial.complete);

    let mut options = fixture.options.clone();
    options.cache = fixture.root.join("state/blank.json");
    let resume = || {
        WarehouseAnalyticsInput::open_resume_for(
            &options,
            NAMESPACE,
            "local",
            Some(&partial.checkpoint),
        )
        .unwrap()
    };
    assert!(resume().is_none());
    drop(Connection::open(crate::analytics_index_path(&options.cache)).unwrap());
    assert!(resume().is_none());
}

#[test]
fn expired_wall_budget_still_commits_one_batch() {
    let fixture = Fixture::new("bounded-wall");
    fixture.seed("first");
    fixture.seed("second");
    let index = crate::analytics_index_path(&fixture.options.cache);
    let root = crate::analytics_store_root(&index).unwrap();
    let initialized = crate::analytics::initialize(&index, None, || false).unwrap();
    let mut config =
        crate::AnalyticsWriterConfig::new(initialized.binding.namespace, index, root.clone());
    config.input_budget = BUDGET;
    config.max_wall_time = Some(Duration::ZERO);
    fixture.admit();
    let handle = initialized
        .owner
        .start_warehouse(config, fixture.options.clone())
        .unwrap();
    assert_eq!(
        handle.publish_and_wait(),
        crate::AnalyticsWriterStatus::Partial { batches: 1 }
    );
    handle.stop_and_join();
    let manifest = semon_asi::read_manifest(&root).unwrap().unwrap();
    assert_eq!(semon_asi::read_live_map(&root, &manifest).unwrap().len(), 1);
}

fn drain(
    input: &mut impl AnalyticsInput<Error = rusqlite::Error>,
) -> BTreeMap<String, semon_asi::AdmittedSession> {
    let mut checkpoint = None;
    let mut sessions = BTreeMap::new();
    for _ in 0..16 {
        let batch = input.read_admitted(checkpoint.as_deref(), BUDGET).unwrap();
        checkpoint = Some(batch.checkpoint);
        for change in batch.changes {
            match change {
                SessionChange::Admitted(session) => {
                    assert!(
                        sessions
                            .insert(session.session_uid.clone(), *session)
                            .is_none()
                    );
                }
                SessionChange::SourceRestored { .. } => {}
                other => panic!("unexpected change {other:?}"),
            }
        }
        if batch.complete {
            assert_eq!(
                batch.reconciliation,
                Reconciliation::ReplaceNamespace {
                    session_uids: sessions.keys().cloned().collect(),
                }
            );
            return sessions;
        }
    }
    panic!("inventory did not terminate");
}

fn logical_rows(
    rows: &BTreeMap<String, semon_asi::AdmittedSession>,
) -> Vec<semon_asi::ProjectedSession> {
    rows.values()
        .map(|session| project(session).unwrap())
        .collect()
}

#[test]
fn warehouse_repo_uses_local_git_metadata_and_caches_by_cwd() {
    let fixture = Fixture::new("repo-origin");
    fixture.admit();
    let repo_dir = fixture.root.join("work/repo");
    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    fs::write(
        repo_dir.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://github.com/example/project.git\n",
    )
    .unwrap();
    let cwd = repo_dir.to_string_lossy().into_owned();
    let input = fixture.open();

    let first = input.repo(Some(&cwd)).unwrap();
    assert_eq!(first.key, "github.com/example/project");
    assert_eq!(first.repo_id.as_deref(), Some("github.com/example/project"));
    fs::remove_file(repo_dir.join(".git/config")).unwrap();
    assert_eq!(input.repo(Some(&cwd)).unwrap(), first);
}

#[test]
fn warehouse_admission_projects_repo_and_branch_only_for_git_cwds() {
    use semon_asi::Cell;

    let fixture = Fixture::new("repo-branch-projection");
    let repo_dir = fixture.root.join("work/repo");
    fs::create_dir_all(repo_dir.join(".git/refs/heads")).unwrap();
    fs::write(
        repo_dir.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://github.com/example/project.git\n",
    )
    .unwrap();
    fs::write(repo_dir.join(".git/HEAD"), "ref: refs/heads/main\n").unwrap();
    fs::write(repo_dir.join(".git/refs/heads/main"), "0123456789abcdef\n").unwrap();
    let repo_cwd = repo_dir.to_string_lossy().into_owned();
    let non_git_cwd = fixture.root.join("scratch");
    fs::create_dir_all(&non_git_cwd).unwrap();
    let non_git_cwd = non_git_cwd.to_string_lossy().into_owned();

    fixture.seed_codex_with_context("git-session", None, 0, &repo_cwd, Some("main"));
    fixture.seed_codex_with_context("non-git-session", None, 0, &non_git_cwd, Some("topic"));
    fixture.admit();

    let rows = drain(&mut fixture.open());
    let git_session = &rows["fixture/codex/git-session"];
    assert_eq!(git_session.session.repo.key, "github.com/example/project");
    assert_eq!(git_session.session.branch.as_deref(), Some("main"));
    let git_projection = project(git_session).unwrap();
    assert_eq!(
        git_projection.tables["dim_repo"][0]["repo_key"],
        Cell::Text(Some("github.com/example/project".into()))
    );
    assert!(
        git_projection.tables["fact_step"].iter().all(|row| {
            row["repo_key"] == Cell::Text(Some("github.com/example/project".into()))
        })
    );

    let non_git_session = &rows["fixture/codex/non-git-session"];
    assert_eq!(non_git_session.session.repo.key, UNKNOWN_REPO_KEY);
    assert_eq!(non_git_session.session.branch, None);
    let non_git_projection = project(non_git_session).unwrap();
    assert_eq!(
        non_git_projection.tables["dim_repo"][0]["repo_key"],
        Cell::Text(Some(UNKNOWN_REPO_KEY.into()))
    );
    assert!(
        non_git_projection.tables["fact_step"]
            .iter()
            .all(|row| { row["repo_key"] == Cell::Text(Some(UNKNOWN_REPO_KEY.into())) })
    );
}

#[test]
fn warehouse_repo_keeps_non_git_and_missing_cwd_unknown() {
    let fixture = Fixture::new("repo-unknown");
    fixture.admit();
    let cwd = fixture.root.join("scratch");
    fs::create_dir_all(&cwd).unwrap();
    let input = fixture.open();

    assert_eq!(
        input.repo(Some(cwd.to_str().unwrap())).unwrap().key,
        UNKNOWN_REPO_KEY
    );
    assert_eq!(input.repo(None).unwrap().key, UNKNOWN_REPO_KEY);
}

#[test]
fn warehouse_repo_recorded_facts_do_not_inspect_local_git() {
    let fixture = Fixture::new("repo-recorded");
    fixture.admit();
    let repo_dir = fixture.root.join("work/repo");
    fs::create_dir_all(repo_dir.join(".git")).unwrap();
    fs::write(
        repo_dir.join(".git/config"),
        "[remote \"origin\"]\n\turl = https://github.com/example/project.git\n",
    )
    .unwrap();
    let cwd = repo_dir.to_string_lossy().into_owned();
    let mut input = fixture.open();
    input.machine = MachineFacts::Recorded(Box::default());

    assert_eq!(input.repo(Some(&cwd)).unwrap().key, UNKNOWN_REPO_KEY);
}

#[test]
fn cold_start_warehouse_matches_semantic_origin() {
    let fixture = Fixture::new("cold");
    fixture.seed("a");
    fixture.seed_codex("codex-fixture", None, 0);
    let capture = crate::test_hooks::register(&fixture.options.cache, |point| {
        assert_ne!(
            point, "runtime_captured",
            "warehouse admission captured runtime"
        );
    });
    fixture.admit();
    drop(capture);
    let path = crate::analytics_index_path(&fixture.options.cache);
    let db = Connection::open(&path).unwrap();
    let (catalog, journal, captures): (i64, i64, i64) = db
        .query_row(
            "SELECT (SELECT count(*) FROM session_catalog),(SELECT count(*) FROM silver_change),
                (SELECT count(*) FROM fact_process_observation)",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert_eq!((catalog, journal, captures), (0, 0, 0));

    let actual = drain(&mut fixture.open());
    assert_eq!(actual.len(), 2);
    assert_eq!(actual["fixture/codex/codex-fixture"].steps.len(), 1);
    assert!(actual.values().all(|session| session.steps.len() == 1));
    // Exercise the real writer and its manifest checkpoint through several batches.
    let mut input = fixture.open();
    let mut store = Store::open(&fixture.root.join("warehouse-analytics")).unwrap();
    assert!(
        !publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            Versions::default(),
            BUDGET
        )
        .unwrap()
        .complete
    );
    assert!(
        publish_cycle(
            &mut store,
            &mut input,
            NAMESPACE,
            Versions::default(),
            BUDGET
        )
        .unwrap()
        .complete
    );
    assert_eq!(store.live_map().len(), 2);
    let projected = logical_rows(&actual);
    assert!(!format!("{projected:?}").contains("PRIVATE-P4-FIXTURE"));

    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let expected = drain(&mut SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap());
    assert_eq!(projected, logical_rows(&expected));
}

#[test]
fn magpie_receipts_change_warehouse_billing_evidence() {
    let fixture = Fixture::new("magpie-cache-unknown");
    fixture.seed("routed");
    fixture.seed("direct");
    fixture.admit();
    let mut baseline = fixture.open();
    baseline.cache_unknown = CacheUnknown::default();
    let before = drain(&mut baseline);
    drop(baseline);
    let uid = "fixture/claude/routed";
    assert!(!before[uid].steps[0].billing.cache_unknown);

    let routing = fixture.root.join("routing");
    fs::create_dir(&routing).unwrap();
    fs::write(
        routing.join("2026-12-01.jsonl"),
        r#"{"session":"routed","responseId":"routed-1","usage":[{"cache_unknown":true}]}"#,
    )
    .unwrap();
    let mut input = fixture.open();
    input.cache_unknown = CacheUnknown::load(&routing);
    let flagged = drain(&mut input);
    drop(input);
    let step = &flagged[uid].steps[0];
    assert!(step.billing.cache_unknown);
    assert_eq!(flagged[uid].usage_coverage, crate::UsageCoverage::Partial);
    assert_ne!(
        flagged[uid].derivation.activity_generation,
        before[uid].derivation.activity_generation
    );
    let direct = "fixture/claude/direct";
    assert_eq!(
        flagged[direct].derivation.activity_generation,
        before[direct].derivation.activity_generation
    );

    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let path = crate::analytics_index_path(&fixture.options.cache);
    let mut legacy = SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap();
    legacy.cache_unknown = CacheUnknown::default().into();
    let budget = InputBudget {
        max_sessions: 4,
        max_steps: 4,
    };
    let initial = legacy.read_admitted(None, budget).unwrap();
    assert!(initial.complete);
    let unchanged = legacy
        .read_admitted(Some(&initial.checkpoint), budget)
        .unwrap();
    assert!(unchanged.changes.is_empty());

    drop(legacy);
    let mut legacy = SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap();
    legacy.cache_unknown = CacheUnknown::load(&routing).into();
    let updated = legacy
        .read_admitted(Some(&initial.checkpoint), budget)
        .unwrap();
    assert!(updated.complete);
    let expected: BTreeMap<_, _> = updated
        .changes
        .into_iter()
        .filter_map(|change| match change {
            SessionChange::Admitted(session) => Some((session.session_uid.clone(), *session)),
            _ => None,
        })
        .collect();
    assert_eq!(logical_rows(&flagged), logical_rows(&expected));
}

#[test]
fn received_receipt_pairs_replace_unrelated_local_pairs_in_one_delta() {
    let fixture = Fixture::new("received-magpie");
    fixture.seed("routed");
    fixture.seed("direct");
    fixture.admit();
    let path = fixture.root.join(crate::MAGPIE_CACHE_RECEIPTS_FILE);
    fs::write(
        &path,
        br#"{"version":1,"pairs":{"receiver-only":["receiver-response"]}}"#,
    )
    .unwrap();
    let open = || {
        WarehouseAnalyticsInput::open_for_with_control(
            &fixture.options,
            NAMESPACE,
            "local",
            Some(&path),
            Default::default(),
        )
        .unwrap()
        .with_bounded_drain(true)
    };
    let initial = open().read_admitted(None, InputBudget::default()).unwrap();
    let saved = decode_checkpoint(&initial.checkpoint).unwrap();
    assert!(initial.complete);
    fs::write(&path, br#"{"version":1,"pairs":{"routed":["routed-1"]}}"#).unwrap();

    let mut input = open();
    assert!(matches!(
        input.resume_bounds(&saved),
        Ok(Drain::Delta { base, through, before: None }) if base == through
    ));
    let next = input
        .read_admitted(Some(&initial.checkpoint), BUDGET)
        .unwrap();
    assert!(next.complete);
    assert_eq!(next.reconciliation, Reconciliation::Incremental);
    assert_eq!(
        decode_checkpoint(&next.checkpoint).unwrap().inventory_walks,
        saved.inventory_walks
    );
    assert!(matches!(
        next.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
            if session.session.native_session_id == "routed" && session.steps[0].billing.cache_unknown
    ));
}

#[test]
fn changed_magpie_receipts_only_reproject_their_owners() {
    let fixture = Fixture::new("magpie-incremental");
    fixture.seed("routed");
    fixture.seed("direct");
    fixture.admit();
    let mut input = fixture.open();
    input.cache_unknown = CacheUnknown::default();
    let initial = input.read_admitted(None, InputBudget::default()).unwrap();
    assert!(initial.complete);
    let revision = input.revision;
    let initial_status = decode_checkpoint(&initial.checkpoint).unwrap();
    assert_eq!(initial_status.inventory_walks.started, 1);
    assert_eq!(initial_status.inventory_walks.fallbacks, 0);

    let routing = fixture.root.join("routing");
    fs::create_dir(&routing).unwrap();
    let receipt = routing.join("receipts.jsonl");
    let read = |checkpoint: &str, response: Option<&str>| {
        if let Some(response) = response {
            fs::write(
                &receipt,
                json!({"session":"routed","responseId":response,"cache_unknown":true}).to_string(),
            )
            .unwrap();
        } else if receipt.exists() {
            fs::remove_file(&receipt).unwrap();
        }
        let mut input = fixture.open();
        input.cache_unknown = CacheUnknown::load(&routing);
        let batch = input.read_admitted(Some(checkpoint), BUDGET).unwrap();
        assert!(batch.complete);
        assert_eq!(batch.reconciliation, Reconciliation::Incremental);
        let previous = decode_checkpoint(checkpoint).unwrap();
        let next = decode_checkpoint(&batch.checkpoint).unwrap();
        assert_eq!(next.incarnation, initial_status.incarnation);
        assert_eq!(next.inventory_walks, previous.inventory_walks);
        assert!(matches!(
            next.cursor,
            Cursor::Incremental { after } if after == revision
        ));
        batch
    };
    let assert_routed = |batch: &AdmittedBatch, flagged| {
        assert!(matches!(
            batch.changes.as_slice(),
            [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
                if session.session.native_session_id == "routed"
                    && session.steps[0].billing.cache_unknown == flagged
        ));
    };
    let added = read(&initial.checkpoint, Some("routed-1"));
    assert_routed(&added, true);
    let unchanged = read(&added.checkpoint, Some("routed-1"));
    assert!(unchanged.changes.is_empty());
    assert_eq!(unchanged.checkpoint, added.checkpoint);
    let rotated = routing.join("rotated.jsonl");
    fs::rename(&receipt, &rotated).unwrap();
    let mut rotated_input = fixture.open();
    rotated_input.cache_unknown = CacheUnknown::load(&routing);
    let rotation = rotated_input
        .read_admitted(Some(&added.checkpoint), BUDGET)
        .unwrap();
    assert!(rotation.complete);
    assert!(rotation.changes.is_empty());
    assert_eq!(rotation.reconciliation, Reconciliation::Incremental);
    assert_eq!(rotation.checkpoint, added.checkpoint);
    fs::rename(rotated, &receipt).unwrap();

    let changed = read(&added.checkpoint, Some("replacement"));
    assert_routed(&changed, false);
    let removed = read(&added.checkpoint, None);
    assert_routed(&removed, false);

    let mut legacy = decode_checkpoint(&initial.checkpoint).unwrap();
    legacy.cache_receipts = CacheReceipts::Fingerprint(String::new());
    legacy.inventory_walks = Default::default();
    let upgraded = read(&encode_checkpoint(&legacy).unwrap(), Some("routed-1"));
    assert_routed(&upgraded, true);
    assert!(
        decode_checkpoint(&upgraded.checkpoint)
            .unwrap()
            .cache_receipts
            .pairs()
            .is_some()
    );
}

#[test]
fn a_receipt_only_delta_resumes_with_pinned_receipts() {
    let fixture = Fixture::new("magpie-paginated");
    fixture.seed("first");
    fixture.seed("second");
    fixture.admit();
    let mut input = fixture.open();
    input.cache_unknown = CacheUnknown::default();
    let initial = input.read_admitted(None, InputBudget::default()).unwrap();
    assert!(initial.complete);

    let routing = fixture.root.join("routing");
    fs::create_dir(&routing).unwrap();
    let receipt = routing.join("receipts.jsonl");
    fs::write(
        &receipt,
        concat!(
            "{\"session\":\"first\",\"responseId\":\"first-1\",\"cache_unknown\":true}\n",
            "{\"session\":\"second\",\"responseId\":\"second-1\",\"cache_unknown\":true}\n",
        ),
    )
    .unwrap();
    input.cache_unknown = CacheUnknown::load(&routing);
    let first = input
        .read_admitted(Some(&initial.checkpoint), BUDGET)
        .unwrap();
    assert!(!first.complete);
    assert!(matches!(
        decode_checkpoint(&first.checkpoint).unwrap().cursor,
        Cursor::WarehouseDelta { base, through, .. } if base == through
    ));

    fs::remove_file(receipt).unwrap();
    let mut resumed = fixture.open();
    resumed.cache_unknown = CacheUnknown::load(&routing);
    let second = resumed
        .read_admitted(Some(&first.checkpoint), BUDGET)
        .unwrap();
    assert!(!second.complete);
    let admitted = |batch: &AdmittedBatch| {
        let [_, SessionChange::Admitted(session)] = batch.changes.as_slice() else {
            panic!("expected one admitted session");
        };
        assert!(session.steps[0].billing.cache_unknown);
        session.session.native_session_id.clone()
    };
    assert_ne!(admitted(&first), admitted(&second));
    let reverted = resumed
        .read_admitted(Some(&second.checkpoint), InputBudget::default())
        .unwrap();
    assert!(reverted.complete);
    assert_eq!(reverted.reconciliation, Reconciliation::Incremental);
    let flags: BTreeMap<_, _> = reverted
        .changes
        .into_iter()
        .filter_map(|change| match change {
            SessionChange::Admitted(session) => Some((
                session.session.native_session_id,
                session.steps[0].billing.cache_unknown,
            )),
            _ => None,
        })
        .collect();
    assert_eq!(
        flags,
        BTreeMap::from([("first".into(), false), ("second".into(), false)])
    );
}

#[test]
fn magpie_matches_continuation_receipts_to_their_native_member() {
    let fixture = Fixture::new("magpie-continuation");
    let root = fixture.seed("a-original");
    fixture.seed("z-resumed");
    let mut root_log = OpenOptions::new().append(true).open(root).unwrap();
    writeln!(
        root_log,
        "{}",
        json!({
            "type":"continued-in", "sessionId":"a-original", "continuedInSessionId":"z-resumed",
            "timestamp":"2026-11-24T00:02:00Z"
        })
    )
    .unwrap();
    drop(root_log);
    fixture.admit();

    let budget = InputBudget {
        max_sessions: 2,
        max_steps: 8,
    };
    let read = |input: &mut dyn AnalyticsInput<Error = rusqlite::Error>,
                checkpoint: Option<&str>| {
        let batch = input.read_admitted(checkpoint, budget).unwrap();
        assert!(batch.complete);
        let mut sessions = batch.changes.into_iter().filter_map(|change| match change {
            SessionChange::Admitted(session) => Some(session),
            _ => None,
        });
        let lineage = sessions.next().unwrap();
        assert!(sessions.next().is_none());
        assert_eq!(lineage.session.native_session_id, "a-original");
        assert_eq!(lineage.source_witness.sources.len(), 2);
        assert_eq!(lineage.steps.len(), 2);
        (lineage, batch.checkpoint)
    };

    let path = crate::analytics_index_path(&fixture.options.cache);
    let mut warehouse = fixture.open();
    warehouse.cache_unknown = CacheUnknown::default();
    let (before, warehouse_checkpoint) = read(&mut warehouse, None);
    assert!(before.steps.iter().all(|step| !step.billing.cache_unknown));
    drop(warehouse);
    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let mut sqlite = SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap();
    sqlite.cache_unknown = CacheUnknown::default().into();
    let (_, sqlite_checkpoint) = read(&mut sqlite, None);
    drop(sqlite);

    let routing = fixture.root.join("routing");
    fs::create_dir(&routing).unwrap();
    fs::write(
        routing.join("2026-12-01.jsonl"),
        r#"{"session":"z-resumed","responseId":"z-resumed-1","usage":[{"cache_unknown":true}]}"#,
    )
    .unwrap();

    let mut warehouse = fixture.open();
    warehouse.cache_unknown = CacheUnknown::load(&routing);
    let (after, _) = read(&mut warehouse, Some(&warehouse_checkpoint));
    assert_ne!(
        before.derivation.activity_generation,
        after.derivation.activity_generation
    );
    let flags: BTreeMap<_, _> = after
        .steps
        .iter()
        .map(|step| {
            (
                step.step_uid.rsplit('/').next().unwrap(),
                step.billing.cache_unknown,
            )
        })
        .collect();
    assert_eq!(
        flags,
        BTreeMap::from([("a-original-1", false), ("z-resumed-1", true)])
    );

    let mut sqlite = SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap();
    sqlite.cache_unknown = CacheUnknown::load(&routing).into();
    let (legacy, _) = read(&mut sqlite, Some(&sqlite_checkpoint));
    assert_eq!(after.steps, legacy.steps);
}

#[test]
fn copilot_session_fact_requires_committed_start_evidence() {
    use semon_asi::Cell;

    let fixture = Fixture::new("copilot-session");
    let id = "00000000-0000-4000-8000-000000000003";
    let path = fixture
        .options
        .copilot_home
        .join(format!("session-state/{id}/events.jsonl"));
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    let mut file = fs::File::create(path).unwrap();
    for record in [
        json!({
            "type":"session.start", "id":"copilot-start", "timestamp":"2026-10-03T08:00:00Z",
            "data":{"sessionId":id, "version":1, "copilotVersion":"1.0.91", "selectedModel":"gpt-test"}
        }),
        json!({
            "type":"session.shutdown", "id":"copilot-stop", "timestamp":"2026-10-03T08:00:01Z",
            "data":{"modelMetrics":{"gpt-test":{"usage":{
                "inputTokens":11,"outputTokens":3,"cacheReadTokens":2,"cacheWriteTokens":0,"reasoningTokens":1
            }}}}
        }),
    ] {
        writeln!(file, "{record}").unwrap();
    }
    drop(file);
    fixture.admit();

    let uid = format!("{NAMESPACE}/copilot/{id}");
    let sessions = drain(&mut fixture.open());
    assert_eq!(sessions.len(), 1);
    let session = &sessions[&uid];
    assert_eq!(session.session.native_session_id, id);
    let rows = project(session).unwrap().tables;
    assert_eq!(rows["dim_session"].len(), 1);
    let row = &rows["dim_session"][0];
    assert_eq!(row["session_uid"], Cell::Text(Some(uid.clone())));
    assert_eq!(row["step_count"], Cell::Integer(Some(0)));
    assert_eq!(row["step_coverage"], Cell::Text(Some("none".into())));
    assert_eq!(row["usage_coverage"], Cell::Text(Some("snapshot".into())));
    assert_eq!(row["reported_usd"], Cell::Float(None));
    for table in ["fact_step", "fact_turn", "fact_tool_call"] {
        assert!(!rows.contains_key(table));
    }

    // Leave the inventory and ledger intact, but remove the committed identity proof.
    let db = Connection::open(crate::analytics_index_path(&fixture.options.cache)).unwrap();
    assert_eq!(
        db.execute(
            "DELETE FROM fact_session_observation WHERE kind='session-id' AND native_id=?1",
            [id],
        )
        .unwrap(),
        1
    );
    let batch = fixture.open().read_admitted(None, BUDGET).unwrap();
    assert!(batch.complete);
    assert!(matches!(
        batch.changes.as_slice(),
        [SessionChange::Pending { session_uid }] if session_uid == &uid
    ));
}

#[test]
fn both_harnesses_preserve_evidence_turns_and_usage() {
    use semon_asi::input::UsageOwner::{Copied, Exclusive};

    let fixture = Fixture::new("usage");
    let first = fixture.seed("a");
    let second = fixture.seed("b");
    for (file, session) in [(&first, "a"), (&second, "b")] {
        let mut file = OpenOptions::new().append(true).open(file).unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type":"assistant", "uuid":"copy-uuid", "sessionId":session,
                "timestamp":"2026-11-24T00:02:00Z", "message":{
                    "id":"copied-message", "role":"assistant", "model":"claude-sonnet-4-5",
                    "content":[{"type":"text","text":"PRIVATE-P4-FIXTURE"}],
                    "usage":{"input_tokens":20,"output_tokens":5}
                }
            })
        )
        .unwrap();
        writeln!(
            file,
            "{}",
            json!({
                "type":"system", "subtype":"compact_boundary", "uuid":"compact-audit",
                "sessionId":session, "timestamp":"2026-11-24T00:03:00Z",
                "compactMetadata":{"trigger":"auto","preTokens":155000}
            })
        )
        .unwrap();
    }
    fixture.seed_codex("codex-root", None, 0);
    fixture.seed_codex("codex-child", Some("codex-root"), 0);
    fixture.admit();
    let actual = drain(&mut fixture.open());
    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let path = crate::analytics_index_path(&fixture.options.cache);
    let expected = drain(&mut SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap());
    assert_eq!(actual.len(), 4);
    assert_eq!(logical_rows(&actual), logical_rows(&expected));
    let repeated = drain(&mut fixture.open());
    for (uid, session) in &actual {
        // The semantic digest includes Catalog role metadata. Compare the
        // portable source evidence, and check the warehouse digest separately.
        assert_eq!(
            session.source_witness.sources,
            expected[uid].source_witness.sources
        );
        assert_eq!(session.source_witness, repeated[uid].source_witness);
        assert_eq!(session.steps, expected[uid].steps);
        assert_eq!(session.compactions, expected[uid].compactions);
    }

    let claude = &actual["fixture/claude/a"];
    assert_eq!(claude.steps[0].usage_owner, Exclusive);
    assert_eq!(claude.steps[1].usage_owner, Copied);
    assert_eq!(claude.steps[0].turn_uid, "fixture/claude/a/t/a-prompt");
    assert_eq!(claude.steps[1].turn_uid, claude.steps[0].turn_uid);
    assert_eq!(claude.compactions.len(), 1);
    let child = &actual["fixture/codex/codex-child"];
    let root = &actual["fixture/codex/codex-root"];
    assert_eq!(
        child.session.parent_session_uid.as_deref(),
        Some(root.session_uid.as_str())
    );
    assert_eq!(child.steps[0].turn_uid, "fixture/codex/codex-child/t/turn");
    assert_eq!(child.steps[0].usage_owner, Exclusive);
    assert_eq!(root.steps[0].model.provider.as_deref(), Some("openai"));
}

#[test]
fn codex_asi_billing_does_not_project_independent_cache_writes() {
    let fixture = Fixture::new("codex-independent-cache-writes");
    fixture.seed_codex("written", None, 11);
    fixture.admit();
    let actual = drain(&mut fixture.open());
    let billing = &actual["fixture/codex/written"].steps[0].billing;
    assert_eq!(billing.input_tokens, 7);
    assert_eq!(billing.cache_write_5m_tokens, 0);
    assert_eq!(billing.cache_write_1h_tokens, 0);
}

#[test]
fn claude_agent_without_sidecar_keeps_storage_parent() {
    let fixture = Fixture::new("storage-parent");
    let parent = fixture.seed("parent");
    let child = parent
        .parent()
        .unwrap()
        .join("parent/subagents/agent-child.jsonl");
    fs::create_dir_all(child.parent().unwrap()).unwrap();
    fs::write(&child, []).unwrap();
    append(&child, "child", 2);

    fixture.admit();
    let actual = drain(&mut fixture.open());
    assert_eq!(actual.len(), 2);
    let child = &actual["fixture/claude/child"];
    assert_eq!(
        child.session.parent_session_uid.as_deref(),
        Some("fixture/claude/parent")
    );
    assert_eq!(child.session.parent_method, ParentMethod::Native);

    crate::refresh_analytics_catalog(&fixture.options, || false).unwrap();
    let path = crate::analytics_index_path(&fixture.options.cache);
    let expected = drain(&mut SqliteAnalyticsInput::open(&path, NAMESPACE).unwrap());
    assert_eq!(logical_rows(&actual), logical_rows(&expected));
}

#[test]
fn watch_rescan_pins_a_drain_and_sees_next_append() {
    let fixture = Fixture::new("watch");
    let path = fixture.seed("a");
    fixture.admit();
    fixture.seed("b");
    fixture.admit();
    let mut input = fixture.open();
    let first = input.read_admitted(None, BUDGET).unwrap();
    assert!(!first.complete);
    assert_eq!(input.read_admitted(None, BUDGET).unwrap(), first);
    append(&path, "a", 2);
    fixture.admit();
    let pinned = input
        .read_admitted(Some(&first.checkpoint), BUDGET)
        .unwrap();
    assert!(pinned.complete);
    let [
        SessionChange::SourceRestored { .. },
        SessionChange::Admitted(session),
    ] = pinned.changes.as_slice()
    else {
        panic!("unexpected watch continuation {:?}", pinned.changes);
    };
    assert_eq!(
        (session.session_uid.as_str(), session.steps.len()),
        ("fixture/claude/a", 1)
    );
    drop(input);
    let updated = drain(&mut fixture.open());
    assert_eq!(updated["fixture/claude/a"].steps.len(), 2);
}

#[test]
fn concurrent_admission_matches_single_run() {
    let fixture = Fixture::new("race");
    let path = fixture.seed("race");
    fixture.admit();
    let count = || {
        drain(&mut fixture.open())["fixture/claude/race"]
            .steps
            .len()
    };
    assert_eq!(count(), 1);
    append(&path, "race", 2);
    let (parsed, ready) = mpsc::channel();
    let (release, continue_scan) = mpsc::channel();
    std::thread::scope(|scope| {
        let options = &fixture.options;
        let stale = scope.spawn(move || {
            events::BEFORE_COMMIT.with(|hook| {
                *hook.borrow_mut() = Some(Box::new(move || {
                    parsed.send(()).unwrap();
                    continue_scan.recv_timeout(Duration::from_secs(20)).unwrap();
                }))
            });
            admit_warehouse(options, || false).unwrap();
        });
        ready.recv_timeout(Duration::from_secs(20)).unwrap();
        append(&path, "race", 3);
        fixture.admit();
        assert_eq!(count(), 3);
        release.send(()).unwrap();
        stale.join().unwrap();
        assert_eq!(count(), 3);
    });
    let baseline = Fixture::new("baseline");
    let path = baseline.seed("race");
    append(&path, "race", 2);
    append(&path, "race", 3);
    baseline.admit();
    assert_eq!(
        logical_rows(&drain(&mut fixture.open())),
        logical_rows(&drain(&mut baseline.open()))
    );
}

#[test]
fn delta_reflects_replacement_and_committed_withdrawal() {
    let fixture = Fixture::new("withdrawal");
    let path = fixture.seed("replace");
    fixture.admit();
    let mut store = Store::open(&fixture.root.join("warehouse-analytics")).unwrap();
    let publish = |store: &mut Store| {
        let mut input = fixture.open();
        assert!(
            publish_cycle(store, &mut input, NAMESPACE, Versions::default(), BUDGET)
                .unwrap()
                .complete
        );
    };
    publish(&mut store);
    let initial = drain(&mut fixture.open());
    let uid = "fixture/claude/replace";
    let replacement = path.with_extension("tmp");
    fs::write(&replacement, []).unwrap();
    append(&replacement, "replace", 2);
    fs::rename(&replacement, &path).unwrap();
    fixture.admit();
    let replaced = drain(&mut fixture.open());
    assert_eq!(replaced[uid].steps.len(), 1);
    assert_ne!(
        replaced[uid].steps[0].step_uid,
        initial[uid].steps[0].step_uid
    );
    assert_ne!(replaced[uid].source_witness, initial[uid].source_witness);
    publish(&mut store);

    // The regular Index owns withdrawals. Source disappearance alone does
    // not let the reader erase or mark a still-admitted warehouse identity.
    let namespace = Namespace::new("local").unwrap();
    let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
    producer.begin_full_scan().unwrap();
    fs::remove_file(path).unwrap();
    fixture.admit();
    assert_eq!(drain(&mut fixture.open()).len(), 1);
    producer.retain(&BTreeSet::new(), &mut false);
    let mut input = fixture.open();
    let batch = input
        .read_admitted(Some(&store.manifest().checkpoints[NAMESPACE]), BUDGET)
        .unwrap();
    assert_eq!(batch.reconciliation, Reconciliation::Incremental);
    assert!(matches!(
        batch.changes.as_slice(),
        [SessionChange::SourceMissing { session_uid, .. }] if session_uid == uid
    ));
    publish(&mut store);
    assert!(store.live_map().contains_key(uid));
    assert!(store.manifest().source_missing.contains_key(uid));
}

#[cfg(unix)]
#[test]
fn single_source_lifecycle_changes_stay_incremental() {
    for operation in [
        "identical",
        "replace",
        "truncate",
        "rotate",
        "rename",
        "delete",
    ] {
        let fixture = Fixture::new(operation);
        let path = fixture.seed("changed");
        let unaffected = fixture.seed("unaffected");
        if matches!(operation, "identical" | "replace") {
            // Keep the replacement edit outside both 4 KiB end windows.
            let padding = "x".repeat(8192);
            let content = fs::read_to_string(&path).unwrap().replace(
                "PRIVATE-P4-FIXTURE",
                &format!("{padding}PRIVATE-P4-FIXTURE{padding}"),
            );
            fs::write(&path, content).unwrap();
        }
        fixture.admit();
        let mut input = fixture.open();
        let initial = input.read_admitted(None, InputBudget::default()).unwrap();
        assert!(initial.complete);
        let mut checkpoint = decode_checkpoint(&initial.checkpoint).unwrap();
        // Count walks started after the initial publication.
        checkpoint.inventory_walks = Default::default();
        let revision = input.revision;
        let invalidated_at = input.invalidated_at;
        let source_at_path = |input: &WarehouseAnalyticsInput| -> (i64, Ledger) {
            input
                .connection
                .query_row(
                    "SELECT source,ledger FROM warehouse_current JOIN warehouse_source USING(source)
                     WHERE path=?1",
                    [path.to_str().unwrap()],
                    |row| Ok((row.get(0)?, row.get::<_, String>(1)?)),
                )
                .map(|(source, ledger)| (source, serde_json::from_str(&ledger).unwrap()))
                .unwrap()
        };
        let (source, ledger) = source_at_path(&input);
        drop(input);

        let moved = path.with_file_name("renamed.jsonl");
        let bytes = fs::read_to_string(&path).unwrap();
        match operation {
            "identical" | "replace" => {
                let replacement = path.with_extension("tmp");
                let content = if operation == "replace" {
                    bytes.replace("PRIVATE-P4-FIXTURE", "PRIVATE-P4-UPDATED")
                } else {
                    bytes.clone()
                };
                assert_eq!(content.len(), bytes.len());
                fs::write(&replacement, content).unwrap();
                fs::rename(replacement, &path).unwrap();
            }
            "truncate" => {
                let end = bytes.find('\n').unwrap() + 1;
                OpenOptions::new()
                    .write(true)
                    .open(&path)
                    .unwrap()
                    .set_len(end as u64)
                    .unwrap();
            }
            "rotate" => {
                fs::rename(&path, path.with_extension("rotated")).unwrap();
                fs::write(&path, []).unwrap();
                append(&path, "changed", 2);
            }
            "rename" => fs::rename(&path, &moved).unwrap(),
            "delete" => fs::remove_file(&path).unwrap(),
            _ => unreachable!(),
        }
        fixture.admit();
        if matches!(operation, "rename" | "delete") {
            let namespace = Namespace::new("local").unwrap();
            let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
            producer.begin_full_scan().unwrap();
            let mut seen = BTreeSet::from([unaffected.to_string_lossy().into_owned()]);
            if operation == "rename" {
                seen.insert(moved.to_string_lossy().into_owned());
            }
            producer.retain(&seen, &mut false);
        }

        let mut input = fixture.open();
        assert_eq!(input.invalidated_at, invalidated_at, "{operation}");
        if operation == "identical" {
            let (next_source, next_ledger) = source_at_path(&input);
            assert_eq!(next_source, source);
            assert_ne!(next_ledger.stat.ino, ledger.stat.ino);
            assert_eq!(next_ledger.stat, events::Stat::of(&path).unwrap());
            assert_eq!(input.revision, revision);
        } else if matches!(operation, "replace" | "truncate" | "rotate") {
            let (next_source, next_ledger) = source_at_path(&input);
            assert_ne!(next_source, source, "{operation}");
            assert_ne!(next_ledger.prefix, ledger.prefix, "{operation}");
            if operation == "replace" {
                assert_eq!(next_ledger.tail, ledger.tail);
            }
        }
        let mut checkpoint = encode_checkpoint(&checkpoint).unwrap();
        let mut admitted = Vec::new();
        let mut missing = Vec::new();
        // A rename pages across the new owner and the old missing identity.
        for page in 0..2 {
            let batch = input.read_admitted(Some(&checkpoint), BUDGET).unwrap();
            assert_eq!(
                batch.reconciliation,
                Reconciliation::Incremental,
                "{operation}"
            );
            checkpoint = batch.checkpoint;
            let walks = decode_checkpoint(&checkpoint).unwrap().inventory_walks;
            assert_eq!((walks.started, walks.fallbacks), (0, 0), "{operation}");
            for change in batch.changes {
                match change {
                    SessionChange::Admitted(session) => admitted.push(session.session_uid),
                    SessionChange::SourceRestored { .. } => {}
                    SessionChange::SourceMissing { session_uid, .. } => missing.push(session_uid),
                    other => panic!("{operation}: {other:?}"),
                }
            }
            if batch.complete {
                break;
            }
            assert_eq!(page, 0, "{operation} did not finish in two pages");
        }
        let expected = match operation {
            "identical" => (None, None),
            "rename" => (
                Some("fixture/claude/renamed"),
                Some("fixture/claude/changed"),
            ),
            "delete" => (None, Some("fixture/claude/changed")),
            _ => (Some("fixture/claude/changed"), None),
        };
        assert_eq!(
            admitted,
            expected.0.into_iter().collect::<Vec<_>>(),
            "{operation}"
        );
        assert_eq!(
            missing,
            expected.1.into_iter().collect::<Vec<_>>(),
            "{operation}"
        );
    }
}

#[test]
fn delta_resumes_after_a_paged_source_retirement() {
    let fixture = Fixture::new("paged-source-retirements");
    let first = fixture.seed("first");
    let second = fixture.seed("second");
    fixture.admit();
    let initial = fixture
        .open()
        .read_admitted(None, InputBudget::default())
        .unwrap();
    assert!(initial.complete);
    let mut checkpoint = decode_checkpoint(&initial.checkpoint).unwrap();
    checkpoint.inventory_walks = Default::default();
    let mut checkpoint = encode_checkpoint(&checkpoint).unwrap();

    fs::remove_file(first).unwrap();
    fs::remove_file(second).unwrap();
    let namespace = Namespace::new("local").unwrap();
    let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
    producer.begin_full_scan().unwrap();
    producer.retain(&BTreeSet::new(), &mut false);

    let mut missing = BTreeSet::new();
    for complete in [false, true] {
        let batch = fixture
            .open()
            .read_admitted(Some(&checkpoint), BUDGET)
            .unwrap();
        assert_eq!(batch.complete, complete);
        assert_eq!(batch.reconciliation, Reconciliation::Incremental);
        let [SessionChange::SourceMissing { session_uid, .. }] = batch.changes.as_slice() else {
            panic!("expected one source retirement, got {:?}", batch.changes);
        };
        assert!(missing.insert(session_uid.clone()));
        checkpoint = batch.checkpoint;
        let saved = decode_checkpoint(&checkpoint).unwrap();
        assert_eq!(saved.inventory_walks, InventoryWalks::default());
        if !complete {
            assert!(matches!(
                saved.cursor,
                Cursor::WarehouseDelta { after_owner, after_ts: Some(0), .. } if after_owner < 0
            ));
        }
    }
    assert_eq!(
        missing,
        BTreeSet::from([
            "fixture/claude/first".into(),
            "fixture/claude/second".into()
        ])
    );
}

#[test]
fn delta_reports_a_live_alias_withdrawn_before_the_merge_is_published() {
    let fixture = Fixture::new("withdraw-unpublished-lineage-member");
    let root = fixture.seed("a-original");
    let continued = fixture.seed("z-resumed");
    fixture.admit();
    let mut store = Store::open(&fixture.root.join("warehouse-analytics")).unwrap();
    let publish = |store: &mut Store| {
        assert!(
            publish_cycle(
                store,
                &mut fixture.open(),
                NAMESPACE,
                Versions::default(),
                InputBudget::default(),
            )
            .unwrap()
            .complete
        );
    };
    publish(&mut store);
    let uid = "fixture/claude/z-resumed";
    assert!(store.live_map().contains_key(uid));
    let mut checkpoint = decode_checkpoint(&store.manifest().checkpoints[NAMESPACE]).unwrap();
    checkpoint.inventory_walks = Default::default();
    let checkpoint = encode_checkpoint(&checkpoint).unwrap();

    let mut log = OpenOptions::new().append(true).open(&root).unwrap();
    writeln!(
        log,
        "{}",
        json!({"type":"continued-in", "sessionId":"a-original", "continuedInSessionId":"z-resumed",
               "timestamp":"2026-11-24T00:02:00Z"})
    )
    .unwrap();
    drop(log);
    fixture.admit();
    let merged = fixture
        .open()
        .read_admitted(Some(&checkpoint), InputBudget::default())
        .unwrap();
    assert!(merged.changes.iter().any(
        |change| matches!(change, SessionChange::Removed { session_uid } if session_uid == uid)
    ));

    fs::remove_file(continued).unwrap();
    let namespace = Namespace::new("local").unwrap();
    let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
    producer.begin_full_scan().unwrap();
    producer.retain(
        &BTreeSet::from([root.to_string_lossy().into_owned()]),
        &mut false,
    );
    let retired = fixture
        .open()
        .read_admitted(Some(&checkpoint), InputBudget::default())
        .unwrap();
    assert!(retired.complete);
    assert_eq!(retired.reconciliation, Reconciliation::Incremental);
    assert_eq!(
        decode_checkpoint(&retired.checkpoint)
            .unwrap()
            .inventory_walks,
        InventoryWalks::default()
    );
    assert!(retired.changes.iter().any(
        |change| matches!(change, SessionChange::SourceMissing { session_uid, .. } if session_uid == uid)
    ));
    publish(&mut store);
    assert!(store.manifest().source_missing.contains_key(uid));
}

#[test]
fn withdrawal_of_the_highest_source_keeps_a_paused_delta_resumable() {
    let fixture = Fixture::new("withdrawal-during-delta");
    let first = fixture.seed("first");
    fixture.admit();
    let last = fixture.seed("last");
    fixture.admit();
    let initial = fixture
        .open()
        .read_admitted(None, InputBudget::default())
        .unwrap();
    assert!(initial.complete);

    append(&first, "first", 2);
    append(&last, "last", 3);
    fixture.admit();
    let mut input = fixture.open();
    let paused = input
        .read_admitted(Some(&initial.checkpoint), BUDGET)
        .unwrap();
    assert!(!paused.complete);
    assert!(matches!(
        decode_checkpoint(&paused.checkpoint).unwrap().cursor,
        Cursor::WarehouseDelta { after_owner, .. } if after_owner == input.through
    ));
    drop(input);

    fs::remove_file(last).unwrap();
    let namespace = Namespace::new("local").unwrap();
    let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
    producer.begin_full_scan().unwrap();
    producer.retain(
        &BTreeSet::from([first.to_string_lossy().into_owned()]),
        &mut false,
    );

    let mut input = fixture.open();
    let rest = input
        .read_admitted(Some(&paused.checkpoint), BUDGET)
        .unwrap();
    assert_eq!(rest.reconciliation, Reconciliation::Incremental);
    assert!(matches!(
        rest.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session)]
            if session.session_uid == "fixture/claude/first"
    ));
    let retired = input.read_admitted(Some(&rest.checkpoint), BUDGET).unwrap();
    assert!(retired.complete);
    assert_eq!(retired.reconciliation, Reconciliation::Incremental);
    assert!(matches!(
        retired.changes.as_slice(),
        [SessionChange::SourceMissing { session_uid, .. }] if session_uid == "fixture/claude/last"
    ));
    let walks = decode_checkpoint(&retired.checkpoint)
        .unwrap()
        .inventory_walks;
    assert_eq!((walks.started, walks.fallbacks), (1, 0));
}

#[test]
fn withdrawing_a_lineage_owner_reprojects_the_surviving_member() {
    let fixture = Fixture::new("withdraw-lineage-owner");
    let root = fixture.seed("original");
    let continued = fixture.seed("resumed");
    let unaffected = fixture.seed("unaffected");
    let mut log = OpenOptions::new().append(true).open(&root).unwrap();
    writeln!(
        log,
        "{}",
        json!({"type":"continued-in", "sessionId":"original", "continuedInSessionId":"resumed",
               "timestamp":"2026-11-24T00:02:00Z"})
    )
    .unwrap();
    fixture.admit();
    let initial = fixture
        .open()
        .read_admitted(None, InputBudget::default())
        .unwrap();
    assert!(initial.complete);
    assert!(initial.changes.iter().any(|change| matches!(change,
        SessionChange::Admitted(session) if session.session_uid == "fixture/claude/original"
            && session.source_witness.sources.len() == 2)));

    fs::remove_file(root).unwrap();
    let namespace = Namespace::new("local").unwrap();
    let mut producer = sqlite::open_index(&fixture.options, &namespace).unwrap();
    producer.begin_full_scan().unwrap();
    let seen = [continued, unaffected]
        .into_iter()
        .map(|path| path.to_string_lossy().into_owned())
        .collect();
    producer.retain(&seen, &mut false);

    let batch = fixture
        .open()
        .read_admitted(Some(&initial.checkpoint), InputBudget::default())
        .unwrap();
    assert!(batch.complete);
    assert_eq!(batch.reconciliation, Reconciliation::Incremental);
    assert!(matches!(batch.changes.as_slice(),
        [SessionChange::SourceRestored { .. }, SessionChange::Admitted(session),
         SessionChange::SourceMissing { session_uid, .. }]
            if session.session_uid == "fixture/claude/resumed"
                && session.source_witness.sources.len() == 1
                && session_uid == "fixture/claude/original"));
}
