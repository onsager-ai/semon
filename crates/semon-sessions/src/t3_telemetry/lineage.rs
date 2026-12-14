//! Read only the IDs and lifecycle fields of T3 app-owned delegations.

use std::collections::{HashMap, HashSet};

use rusqlite::Connection;
use semon_asi::{
    projection::t3::{Delegation, DelegationRun, Lineage, LineageCoverage, Thread},
    schema::T3_DELEGATION_STATUS,
};

use super::{optional_time, required_time, rows};

// These projected columns come from T3's Subagents migration. The remote
// identifiers are scalar fields in the same record's JSON.
const DISPATCHES: &str = "
    SELECT subagent_id, thread_id, run_id, parent_node_id, child_thread_id,
           json_type(payload_json, '$.remoteChild') IS NOT NULL,
           CASE WHEN json_type(payload_json, '$.remoteChild.environmentId') = 'text'
                THEN payload_json ->> '$.remoteChild.environmentId' END,
           CASE WHEN json_type(payload_json, '$.remoteChild.threadId') = 'text'
                THEN payload_json ->> '$.remoteChild.threadId' END,
           CASE WHEN json_type(payload_json, '$.remoteChild.runId') = 'text'
                THEN payload_json ->> '$.remoteChild.runId' END,
           status, started_at, completed_at, updated_at
      FROM orchestration_v2_projection_subagents
     WHERE origin = 'app_owned'
     ORDER BY subagent_id";

const RUN_KEYS: &str = "
    SELECT r.run_id, r.thread_id, r.requested_at,
           CASE WHEN json_type(r.payload_json, '$.delegatedTaskId') = 'text'
                THEN r.payload_json ->> '$.delegatedTaskId' END,
           CASE WHEN json_type(r.payload_json, '$.restartContinuationOfRunId') = 'text'
                THEN r.payload_json ->> '$.restartContinuationOfRunId' END,
           CASE WHEN json_type(r.payload_json, '$.manualContinuationOfRunId') = 'text'
                THEN r.payload_json ->> '$.manualContinuationOfRunId' END,
           CASE WHEN json_type(r.payload_json, '$.usageLimitContinuationOfRunId') = 'text'
                THEN r.payload_json ->> '$.usageLimitContinuationOfRunId' END
      FROM orchestration_v2_projection_runs r
     WHERE r.thread_id IN (
           SELECT child_thread_id FROM orchestration_v2_projection_subagents
            WHERE origin = 'app_owned' AND child_thread_id IS NOT NULL
           UNION
           SELECT thread_id FROM orchestration_v2_projection_threads
            WHERE json_extract(payload_json, '$.lineage.relationshipToParent') = 'subagent'
     )
     ORDER BY r.run_id";

// The initial child run does not necessarily carry delegatedTaskId. T3
// records its target run in the spawn transfer, keyed to the task's turn item.
const SPAWNS: &str = "
    SELECT DISTINCT x.target_run_id, d.subagent_id
      FROM orchestration_v2_projection_context_transfers x
      JOIN orchestration_v2_projection_turn_items i
        ON i.turn_item_id = json_extract(x.payload_json, '$.sourcePoint.turnItemId')
       AND i.type = 'subagent' AND i.thread_id = x.source_thread_id
      JOIN orchestration_v2_projection_subagents d
        ON d.subagent_id = i.node_id AND d.thread_id = i.thread_id AND d.run_id = i.run_id
       AND d.child_thread_id = x.target_thread_id AND d.origin = 'app_owned'
      JOIN orchestration_v2_projection_runs r
        ON r.run_id = x.target_run_id AND r.thread_id = x.target_thread_id
     WHERE x.type = 'subagent_spawn' AND x.status = 'consumed'
       AND json_extract(x.payload_json, '$.sourcePoint.threadId') = d.thread_id
       AND json_extract(x.payload_json, '$.sourcePoint.runId') = d.run_id";

// T3 records the run it targeted when cancelling an app-owned local task,
// including an active run with no delegatedTaskId of its own.
const CANCELLATIONS: &str = "
    SELECT r.run_id, d.subagent_id
      FROM orchestration_v2_projection_subagents d
      JOIN orchestration_v2_projection_runs r
        ON r.run_id = (d.payload_json ->> '$.cancelledRunId')
       AND r.thread_id = d.child_thread_id
     WHERE d.origin = 'app_owned'
       AND json_type(d.payload_json, '$.cancelledRunId') = 'text'
       AND json_type(d.payload_json, '$.remoteChild') IS NULL
     ORDER BY d.subagent_id";

pub(super) fn read(
    db: &Connection,
    threads: &[Thread],
    runs: &[semon_asi::projection::t3::Run],
    control: &crate::ProgressControl,
) -> rusqlite::Result<Lineage> {
    let has_columns = |table: &str, required: &[&str]| {
        let seen: HashSet<_> = rows(
            db,
            "SELECT name FROM pragma_table_info(?1)",
            [table],
            |row| row.get::<_, String>(0),
        )?
        .into_iter()
        .collect();
        Ok::<_, rusqlite::Error>(required.iter().all(|column| seen.contains(*column)))
    };
    if !has_columns(
        "orchestration_v2_projection_subagents",
        &[
            "subagent_id",
            "thread_id",
            "run_id",
            "parent_node_id",
            "child_thread_id",
            "origin",
            "status",
            "started_at",
            "completed_at",
            "updated_at",
            "payload_json",
        ],
    )? {
        return Ok(Lineage {
            coverage: LineageCoverage::Unsupported,
            ..Lineage::default()
        });
    }
    let has_spawn = has_columns(
        "orchestration_v2_projection_context_transfers",
        &[
            "target_run_id",
            "source_thread_id",
            "target_thread_id",
            "type",
            "status",
            "payload_json",
        ],
    )? && has_columns(
        "orchestration_v2_projection_turn_items",
        &["turn_item_id", "thread_id", "run_id", "node_id", "type"],
    )?;
    let local_threads: HashMap<_, _> = threads
        .iter()
        .map(|thread| (thread.thread_id.as_str(), thread))
        .collect();
    let local_runs: HashMap<_, _> = runs
        .iter()
        .map(|run| (run.run_id.as_str(), run.thread_id.as_str()))
        .collect();
    let mut dispatches = rows(db, DISPATCHES, [], |row| {
        let status: String = row.get(9)?;
        let remote: bool = row.get(5)?;
        let mut dispatch = Delegation {
            delegate_id: row.get(0)?,
            parent_thread_id: row.get(1)?,
            parent_run_id: row.get(2)?,
            parent_node_id: row.get(3)?,
            child_thread_id: row.get(4)?,
            remote_environment_id: row.get(6)?,
            remote_thread_id: row.get(7)?,
            remote_run_id: row.get(8)?,
            status: if T3_DELEGATION_STATUS.contains(&status.as_str()) {
                status
            } else {
                "unknown".into()
            },
            started_at: optional_time(row, 10)?,
            completed_at: optional_time(row, 11)?,
            updated_at: required_time(row, 12)?,
            ambiguity_reason: None,
        };
        dispatch.ambiguity_reason =
            dispatch_reason(&dispatch, remote, &local_threads, &local_runs).map(str::to_owned);
        Ok(dispatch)
    })?;
    let mut spawns = HashMap::<String, Vec<String>>::new();
    if has_spawn {
        for (run_id, delegate_id) in rows(db, SPAWNS, [], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })? {
            spawns.entry(run_id).or_default().push(delegate_id);
        }
    }
    let mut cancellations = HashMap::<String, Vec<String>>::new();
    for (run_id, delegate_id) in rows(db, CANCELLATIONS, [], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
    })? {
        cancellations.entry(run_id).or_default().push(delegate_id);
    }
    let candidates = rows(db, RUN_KEYS, [], |row| {
        let id: String = row.get(0)?;
        Ok(Candidate {
            spawned: spawns.remove(&id).unwrap_or_default(),
            cancelled: cancellations.remove(&id).unwrap_or_default(),
            id,
            thread: row.get(1)?,
            requested_at: required_time(row, 2)?,
            direct: row.get(3)?,
            previous: [row.get::<_, Option<String>>(4)?, row.get(5)?, row.get(6)?],
        })
    })?;
    let child_runs = resolve_runs(&dispatches, &candidates, control)?;
    let bound: HashSet<_> = child_runs
        .iter()
        .filter_map(|run| run.delegate_id.as_deref())
        .collect();
    for dispatch in &mut dispatches {
        if dispatch.ambiguity_reason.is_none() && !bound.contains(dispatch.delegate_id.as_str()) {
            dispatch.ambiguity_reason = Some("child_run_unmatched".into());
        }
    }
    let lineage = Lineage {
        coverage: if has_spawn {
            LineageCoverage::Supported
        } else {
            LineageCoverage::Partial
        },
        dispatches,
        child_runs,
    };
    if !lineage.has_valid_ids() {
        return Ok(Lineage {
            coverage: LineageCoverage::InvalidIdentifiers,
            ..Lineage::default()
        });
    }
    if !lineage.is_valid(threads, runs) {
        return Err(rusqlite::Error::InvalidQuery);
    }
    Ok(lineage)
}

fn dispatch_reason(
    dispatch: &Delegation,
    remote: bool,
    threads: &HashMap<&str, &Thread>,
    runs: &HashMap<&str, &str>,
) -> Option<&'static str> {
    let parent = dispatch.parent_thread_id.as_str();
    if !threads.contains_key(parent)
        || dispatch
            .parent_run_id
            .as_deref()
            .and_then(|id| runs.get(id))
            != Some(&parent)
    {
        return Some("parent_run_unmatched");
    }
    if remote {
        return Some(
            match (
                &dispatch.child_thread_id,
                &dispatch.remote_environment_id,
                &dispatch.remote_thread_id,
                &dispatch.remote_run_id,
            ) {
                (Some(_), _, _, _) => "conflicting_child_location",
                (None, Some(_), Some(_), Some(_)) => "remote_origin_unmapped",
                (None, Some(_), Some(_), None) => "remote_run_missing",
                _ => "remote_reference_incomplete",
            },
        );
    }
    let Some(child) = dispatch
        .child_thread_id
        .as_deref()
        .and_then(|id| threads.get(id))
    else {
        return Some("child_thread_unmatched");
    };
    if child.root_thread_id.is_none() || threads[parent].root_thread_id.is_none() {
        return Some("broken_or_cyclic_thread_lineage");
    }
    if child.thread_id == parent
        || child.parent_thread_id.as_deref() != Some(parent)
        || !child.is_subagent()
    {
        return Some("child_thread_parent_mismatch");
    }
    None
}

struct Candidate {
    id: String,
    thread: String,
    requested_at: i64,
    direct: Option<String>,
    spawned: Vec<String>,
    cancelled: Vec<String>,
    previous: [Option<String>; 3],
}

type Binding<'a> = Result<(&'a str, &'static str), &'static str>;

fn resolve_runs(
    dispatches: &[Delegation],
    candidates: &[Candidate],
    control: &crate::ProgressControl,
) -> rusqlite::Result<Vec<DelegationRun>> {
    let by_delegate: HashMap<_, _> = dispatches
        .iter()
        .map(|dispatch| (dispatch.delegate_id.as_str(), dispatch))
        .collect();
    let by_run: HashMap<_, _> = candidates
        .iter()
        .map(|run| (run.id.as_str(), run))
        .collect();
    let mut bindings = HashMap::<&str, Binding<'_>>::new();
    let mut path = Vec::new();
    let mut output = Vec::new();
    for run in candidates.iter().filter(|run| {
        run.direct.is_some()
            || !run.spawned.is_empty()
            || !run.cancelled.is_empty()
            || run.previous.iter().any(Option::is_some)
    }) {
        let mut current = run;
        let mut binding = loop {
            control.check_sqlite()?;
            if let Some(&binding) = bindings.get(current.id.as_str()) {
                break binding;
            }
            let explicit = direct_binding(current, &by_delegate);
            if let Some(Err(reason)) = explicit {
                break Err(reason);
            }
            let mut previous = current.previous.iter().flatten();
            let Some(first) = previous.next() else {
                break explicit.unwrap_or(Err("child_run_unmatched"));
            };
            if previous.any(|other| other != first) {
                break Err("conflicting_run_evidence");
            }
            let Some(prior) = by_run
                .get(first.as_str())
                .filter(|prior| prior.thread == run.thread)
            else {
                break Err("continuation_run_unmatched");
            };
            bindings.insert(&current.id, Err("cyclic_run_continuation"));
            path.push((current.id.as_str(), explicit));
            current = prior;
        };
        bindings.insert(current.id.as_str(), binding);
        for (id, explicit) in path.drain(..).rev() {
            binding = binding.and_then(|(inherited, _)| match explicit {
                Some(Ok((explicit, _))) if explicit != inherited => Err("conflicting_run_evidence"),
                Some(explicit) => explicit,
                None => Ok((inherited, "continuation")),
            });
            bindings.insert(id, binding);
        }
        let mut observation = DelegationRun {
            delegate_id: None,
            child_thread_id: run.thread.clone(),
            child_run_id: run.id.clone(),
            requested_at: run.requested_at,
            evidence: None,
            ambiguity_reason: None,
        };
        match binding {
            Ok((id, evidence)) => {
                observation.delegate_id = Some(id.into());
                observation.evidence = Some(evidence.into());
            }
            Err(reason) => observation.ambiguity_reason = Some(reason.into()),
        }
        output.push(observation);
    }
    Ok(output)
}

fn direct_binding<'a>(
    run: &'a Candidate,
    dispatches: &HashMap<&str, &Delegation>,
) -> Option<Binding<'a>> {
    let mut evidence = run
        .direct
        .iter()
        .map(|id| (id, "delegated_task_id"))
        .chain(run.spawned.iter().map(|id| (id, "spawn_transfer")))
        .chain(run.cancelled.iter().map(|id| (id, "cancelled_run_id")));
    let (id, kind) = evidence.next()?;
    if evidence.any(|(other, _)| other != id) {
        return Some(Err("conflicting_run_evidence"));
    }
    Some(match dispatches.get(id.as_str()) {
        Some(dispatch) if dispatch.child_thread_id.as_deref() == Some(run.thread.as_str()) => {
            match dispatch.ambiguity_reason.as_deref() {
                None => Ok((id, kind)),
                Some("broken_or_cyclic_thread_lineage") => Err("broken_or_cyclic_thread_lineage"),
                Some(_) => Err("dispatch_unresolved"),
            }
        }
        _ => Err("delegate_unmatched"),
    })
}
