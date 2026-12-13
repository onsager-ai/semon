//! Body-free T3 dispatch and child-run identities.

use std::collections::{BTreeMap, BTreeSet, HashSet};

use serde::{Deserialize, Serialize};

use crate::schema::{T3_DELEGATION_REASON, T3_DELEGATION_RUN_EVIDENCE, T3_DELEGATION_STATUS};

use super::super::{Cell, Row, row, text, time};
use super::{Run, Thread};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum LineageCoverage {
    #[default]
    Unavailable,
    Unsupported,
    Partial,
    Supported,
    OmittedForSize,
    InvalidIdentifiers,
}

impl LineageCoverage {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "unavailable",
            Self::Unsupported => "unsupported",
            Self::Partial => "partial",
            Self::Supported => "supported",
            Self::OmittedForSize => "omitted_for_size",
            Self::InvalidIdentifiers => "invalid_identifiers",
        }
    }
}

#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Lineage {
    pub coverage: LineageCoverage,
    pub dispatches: Vec<Delegation>,
    pub child_runs: Vec<DelegationRun>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Delegation {
    pub delegate_id: String,
    pub parent_thread_id: String,
    pub parent_run_id: Option<String>,
    pub parent_node_id: String,
    pub child_thread_id: Option<String>,
    pub remote_environment_id: Option<String>,
    pub remote_thread_id: Option<String>,
    pub remote_run_id: Option<String>,
    pub status: String,
    pub started_at: Option<i64>,
    pub completed_at: Option<i64>,
    pub updated_at: i64,
    pub ambiguity_reason: Option<String>,
}

#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DelegationRun {
    pub delegate_id: Option<String>,
    pub child_thread_id: String,
    pub child_run_id: String,
    pub requested_at: i64,
    pub evidence: Option<String>,
    pub ambiguity_reason: Option<String>,
}

impl Lineage {
    /// A verified edge needs its dispatch, child observation, and exact base rows.
    pub fn is_valid(&self, threads: &[Thread], runs: &[Run]) -> bool {
        if !matches!(
            self.coverage,
            LineageCoverage::Supported | LineageCoverage::Partial
        ) {
            return self.dispatches.is_empty() && self.child_runs.is_empty();
        }
        if !self.has_valid_ids() {
            return false;
        }
        let mut dispatches = BTreeSet::new();
        let mut resolved = BTreeMap::new();
        for dispatch in &self.dispatches {
            if !T3_DELEGATION_STATUS.contains(&dispatch.status.as_str())
                || !valid_enum(&dispatch.ambiguity_reason, T3_DELEGATION_REASON)
                || !dispatches.insert(dispatch.delegate_id.as_str())
            {
                return false;
            }
            if dispatch.ambiguity_reason.is_none() {
                let Some(child) = &dispatch.child_thread_id else {
                    return false;
                };
                if dispatch.remote_environment_id.is_some()
                    || dispatch.remote_thread_id.is_some()
                    || dispatch.remote_run_id.is_some()
                    || dispatch.parent_run_id.is_none()
                {
                    return false;
                }
                resolved.insert((dispatch.delegate_id.as_str(), child.as_str()), false);
            } else if dispatch.ambiguity_reason.as_deref() == Some("remote_origin_unmapped")
                && (dispatch.child_thread_id.is_some()
                    || dispatch.remote_environment_id.is_none()
                    || dispatch.remote_thread_id.is_none()
                    || dispatch.remote_run_id.is_none())
            {
                return false;
            }
        }
        let mut child_run_ids = BTreeSet::new();
        for run in &self.child_runs {
            if !valid_enum(&run.ambiguity_reason, T3_DELEGATION_REASON)
                || !valid_enum(&run.evidence, T3_DELEGATION_RUN_EVIDENCE)
                || !child_run_ids.insert(run.child_run_id.as_str())
            {
                return false;
            }
            match run.delegate_id.as_deref() {
                Some(id) if run.evidence.is_some() && run.ambiguity_reason.is_none() => {
                    let Some(observed) = resolved.get_mut(&(id, run.child_thread_id.as_str()))
                    else {
                        return false;
                    };
                    *observed = true;
                }
                None if run.evidence.is_none() && run.ambiguity_reason.is_some() => {}
                _ => return false,
            }
        }
        resolved.into_values().all(|observed| observed) && self.has_base_rows(threads, runs)
    }
    pub fn has_valid_ids(&self) -> bool {
        self.dispatches.iter().all(|dispatch| {
            dispatch
                .parent_run_id
                .iter()
                .chain(&dispatch.child_thread_id)
                .chain(&dispatch.remote_environment_id)
                .chain(&dispatch.remote_thread_id)
                .chain(&dispatch.remote_run_id)
                .chain([
                    &dispatch.delegate_id,
                    &dispatch.parent_thread_id,
                    &dispatch.parent_node_id,
                ])
                .all(|id| valid_id(id))
        }) && self
            .child_runs
            .iter()
            .all(|run| valid_id(&run.child_thread_id) && valid_id(&run.child_run_id))
    }

    /// Verified edges must retain their local endpoints in the same snapshot.
    fn has_base_rows(&self, threads: &[Thread], runs: &[Run]) -> bool {
        if self.dispatches.is_empty() && self.child_runs.is_empty() {
            return true;
        }
        let threads: HashSet<_> = threads.iter().map(|row| row.thread_id.as_str()).collect();
        let runs: HashSet<_> = runs
            .iter()
            .map(|row| (row.thread_id.as_str(), row.run_id.as_str()))
            .collect();
        self.dispatches.iter().all(|dispatch| {
            let reason = dispatch.ambiguity_reason.as_deref();
            if reason.is_some() && reason != Some("remote_origin_unmapped") {
                return true;
            }
            let parent = dispatch.parent_thread_id.as_str();
            threads.contains(parent)
                && dispatch
                    .parent_run_id
                    .as_deref()
                    .is_some_and(|run| runs.contains(&(parent, run)))
                && (reason.is_some()
                    || dispatch
                        .child_thread_id
                        .as_deref()
                        .is_some_and(|child| threads.contains(child)))
        }) && self
            .child_runs
            .iter()
            .all(|run| runs.contains(&(run.child_thread_id.as_str(), run.child_run_id.as_str())))
    }
}

// T3 entity IDs are trimmed, nonblank strings. Derived IDs can expand through
// prefixes and URI encoding, so the transport byte limit bounds their size.
fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.trim() == id && !id.chars().any(char::is_control)
}

fn valid_enum(value: &Option<String>, values: &[&str]) -> bool {
    value.as_deref().is_none_or(|value| values.contains(&value))
}

pub(super) fn project(machine: &str, lineage: Lineage) -> (Vec<Row>, Vec<Row>) {
    let dispatches = lineage
        .dispatches
        .into_iter()
        .map(|dispatch| {
            row([
                ("machine_key", text(machine)),
                ("delegate_id", Cell::Text(Some(dispatch.delegate_id))),
                (
                    "parent_thread_id",
                    Cell::Text(Some(dispatch.parent_thread_id)),
                ),
                ("parent_run_id", Cell::Text(dispatch.parent_run_id)),
                ("parent_node_id", Cell::Text(Some(dispatch.parent_node_id))),
                ("child_thread_id", Cell::Text(dispatch.child_thread_id)),
                (
                    "remote_environment_id",
                    Cell::Text(dispatch.remote_environment_id),
                ),
                ("remote_thread_id", Cell::Text(dispatch.remote_thread_id)),
                ("remote_run_id", Cell::Text(dispatch.remote_run_id)),
                ("status", Cell::Text(Some(dispatch.status))),
                ("started_at", time(dispatch.started_at)),
                ("completed_at", time(dispatch.completed_at)),
                ("updated_at", time(Some(dispatch.updated_at))),
                ("ambiguity_reason", Cell::Text(dispatch.ambiguity_reason)),
            ])
        })
        .collect();
    let runs = lineage
        .child_runs
        .into_iter()
        .map(|run| {
            row([
                ("machine_key", text(machine)),
                ("delegate_id", Cell::Text(run.delegate_id)),
                ("child_thread_id", Cell::Text(Some(run.child_thread_id))),
                ("child_run_id", Cell::Text(Some(run.child_run_id))),
                ("requested_at", time(Some(run.requested_at))),
                ("evidence", Cell::Text(run.evidence)),
                ("ambiguity_reason", Cell::Text(run.ambiguity_reason)),
            ])
        })
        .collect();
    (dispatches, runs)
}
