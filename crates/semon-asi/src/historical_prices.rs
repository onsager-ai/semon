//! Restore recorded v5 step valuations from an explicit local custody export.

use std::{
    collections::{HashMap, HashSet},
    path::Path,
};

use crate::{
    Cell, Error, Result, Row,
    export::verify_v5_price_export,
    input::{AdmittedSession, RecordedCost},
    parquet_io::{int_column, visit_batches},
    projection::step_row,
    publish::batch_columns_to_rows,
    schema::FACT_STEP,
    store::read_live_map,
};

const MATCH_COLUMNS: &[&str] = &[
    "session_uid",
    "ts",
    "model_key",
    "usage_owner",
    "input_tokens",
    "output_tokens",
    "cache_read_tokens",
    "cache_write_5m_tokens",
    "cache_write_1h_tokens",
    "reasoning_tokens",
    "web_search_requests",
    "speed",
    "service_tier",
    "prompt_size_tokens",
    "split_unknown",
];

const COMPONENTS: [(&str, &str); 4] = [
    ("input_usd", "input"),
    ("cache_read_usd", "cache_read"),
    ("cache_write_usd", "cache_write"),
    ("output_usd", "output"),
];

struct HistoricalStep {
    evidence: Row,
    cost: RecordedCost,
}

/// Local, generation-bound step estimates. This supplies no price intervals.
pub struct HistoricalPrices {
    version: String,
    steps: HashMap<String, HistoricalStep>,
}

impl HistoricalPrices {
    pub fn read(bundle: &Path, namespace: &str, origin_incarnation: &str) -> Result<Self> {
        let (manifest, digest) = verify_v5_price_export(bundle, namespace, origin_incarnation)?;
        let version = format!("custody-v5:{digest}");
        let live = read_live_map(bundle, &manifest)?;
        let mut seen = HashSet::new();
        let mut steps = HashMap::new();
        // The explicit v5 custody format predates the input-cache evidence flag.
        let columns = FACT_STEP
            .columns
            .iter()
            .filter(|column| column.name != "cache_unknown");
        for file in manifest.files_of(FACT_STEP.name) {
            visit_batches(&bundle.join("analytics").join(&file.path), None, |batch| {
                let generations = int_column(&batch, "_gen")?;
                let rows = batch_columns_to_rows(FACT_STEP.name, columns.clone(), &batch)?;
                for (mut row, generation) in rows.into_iter().zip(generations.iter()) {
                    let Cell::Text(Some(session_uid)) = &row["session_uid"] else {
                        return Err(Error::invalid("v5 step lacks a session UID"));
                    };
                    let generation =
                        generation.ok_or_else(|| Error::invalid("v5 step lacks a generation"))?;
                    if live.get(session_uid) != Some(&generation) {
                        continue;
                    }
                    let Some(Cell::Text(Some(uid))) = row.remove("step_uid") else {
                        return Err(Error::invalid("live v5 step lacks a step UID"));
                    };
                    if !seen.insert(uid.clone()) {
                        return Err(Error::invalid("duplicate live v5 step UID"));
                    }
                    let estimate = amount(&row["usd_est"])?;
                    match (&row["price_status"], estimate) {
                        (Cell::Text(Some(status)), None) if status == "unpriced" => continue,
                        (Cell::Text(Some(status)), Some(_)) if status == "priced" => {}
                        _ => return Err(Error::invalid("invalid v5 step pricing status")),
                    }
                    let Cell::Text(Some(old_version)) = &row["price_version"] else {
                        return Err(Error::invalid("v5 priced step lacks a price version"));
                    };
                    let mut cost = RecordedCost {
                        usd_est: estimate,
                        price_version: format!("{version}:{old_version}"),
                        components: Default::default(),
                    };
                    for (column, kind) in COMPONENTS {
                        if let Some(value) = amount(&row[column])? {
                            cost.components.insert(kind.into(), value);
                        }
                    }
                    row.retain(|column, _| MATCH_COLUMNS.contains(column));
                    steps.insert(
                        uid,
                        HistoricalStep {
                            evidence: row,
                            cost,
                        },
                    );
                }
                Ok(())
            })?;
        }
        Ok(Self { version, steps })
    }

    pub fn version(&self) -> &str {
        &self.version
    }

    /// Apply to matching, currently unpriced step facts before ASI publication.
    pub fn apply(&self, session: &mut AdmittedSession) -> Result<()> {
        let mut restored = false;
        for step in &mut session.steps {
            if step.billing.cache_unknown || step.cost.usd_est.is_some() {
                continue;
            }
            let Some(old) = self.steps.get(&step.step_uid) else {
                continue;
            };
            let current = step_row(&session.session_uid, &session.session.repo.key, step)?;
            if old
                .evidence
                .iter()
                .all(|(column, value)| current.get(column) == Some(value))
            {
                step.cost = old.cost.clone();
                restored = true;
            }
        }
        if restored {
            session.versions.price = format!("{}+{}", session.versions.price, self.version);
        }
        Ok(())
    }
}

fn amount(cell: &Cell) -> Result<Option<f64>> {
    match *cell {
        Cell::Float(None) => Ok(None),
        Cell::Float(Some(value)) if value.is_finite() && value >= 0.0 => Ok(Some(value)),
        _ => Err(Error::invalid("invalid recorded v5 step amount")),
    }
}
