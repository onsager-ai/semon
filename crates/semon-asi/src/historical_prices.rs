//! Restore recorded v5 step valuations from an explicit local custody export.

use std::{collections::HashSet, path::Path};

use sha2::{Digest, Sha256};

use crate::{
    Cell, Error, Result, Row,
    export::verify_v5_price_export,
    parquet_io::{int_column, visit_batches},
    publish::batch_columns_to_rows,
    schema::{FACT_STEP, LEGACY_STEP_COST},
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

#[derive(Debug, PartialEq)]
pub struct PriceOverrideRow {
    pub step_uid: String,
    pub evidence_sha256: String,
    pub usd_est: f64,
    pub input_usd: Option<f64>,
    pub cache_read_usd: Option<f64>,
    pub cache_write_usd: Option<f64>,
    pub output_usd: Option<f64>,
    pub override_version: String,
    pub override_source: String,
}

/// Hash only the typed evidence required by the verified v5 custody contract.
pub fn step_evidence_sha256(row: &Row) -> Result<String> {
    let mut hash = Sha256::new();
    for &column in MATCH_COLUMNS {
        let cell = row
            .get(column)
            .ok_or_else(|| Error::invalid(format!("missing custody evidence column {column}")))?;
        match cell {
            Cell::Text(value) => {
                hash.update([0, u8::from(value.is_some())]);
                if let Some(value) = value {
                    hash.update((value.len() as u64).to_be_bytes());
                    hash.update(value.as_bytes());
                }
            }
            Cell::Integer(value) => hash_fixed(&mut hash, 1, value.map(i64::to_be_bytes)),
            Cell::Float(value) => hash_fixed(&mut hash, 2, value.map(f64::to_be_bytes)),
            Cell::Boolean(value) => hash_fixed(&mut hash, 3, value.map(|v| [u8::from(v)])),
            Cell::Timestamp(value) => hash_fixed(&mut hash, 4, value.map(i64::to_be_bytes)),
            Cell::IntegerList(_) => return Err(Error::invalid("invalid custody evidence type")),
        }
    }
    Ok(hex::encode(hash.finalize()))
}

fn hash_fixed<const N: usize>(hash: &mut Sha256, tag: u8, value: Option<[u8; N]>) {
    hash.update([tag, u8::from(value.is_some())]);
    if let Some(value) = value {
        hash.update(value);
    }
}

/// Local, generation-bound step estimates. This supplies no price intervals.
pub struct HistoricalPrices {
    overrides: Vec<PriceOverrideRow>,
}

impl HistoricalPrices {
    pub fn read(bundle: &Path, namespace: &str, origin_incarnation: &str) -> Result<Self> {
        let (manifest, digest) = verify_v5_price_export(bundle, namespace, origin_incarnation)?;
        let version = format!("custody-v5:{digest}");
        let live = manifest.read_live(&bundle.join("analytics"))?;
        let mut seen = HashSet::new();
        let mut overrides = Vec::new();
        let columns = FACT_STEP
            .columns
            .iter()
            .filter(|column| column.name == "step_uid" || MATCH_COLUMNS.contains(&column.name))
            .chain(LEGACY_STEP_COST);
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
                    let usd_est = match (&row["price_status"], amount(&row["usd_est"])?) {
                        (Cell::Text(Some(status)), None) if status == "unpriced" => continue,
                        (Cell::Text(Some(status)), Some(estimate)) if status == "priced" => {
                            estimate
                        }
                        _ => return Err(Error::invalid("invalid v5 step pricing status")),
                    };
                    let Cell::Text(Some(old_version)) = &row["price_version"] else {
                        return Err(Error::invalid("v5 priced step lacks a price version"));
                    };
                    overrides.push(PriceOverrideRow {
                        step_uid: uid,
                        evidence_sha256: step_evidence_sha256(&row)?,
                        usd_est,
                        input_usd: amount(&row["input_usd"])?,
                        cache_read_usd: amount(&row["cache_read_usd"])?,
                        cache_write_usd: amount(&row["cache_write_usd"])?,
                        output_usd: amount(&row["output_usd"])?,
                        override_version: format!("{version}:{old_version}"),
                        override_source: "custody_v5".into(),
                    });
                }
                Ok(())
            })?;
        }
        overrides.sort_unstable_by(|a, b| a.step_uid.cmp(&b.step_uid));
        Ok(Self { overrides })
    }

    pub fn override_rows(&self) -> &[PriceOverrideRow] {
        &self.overrides
    }
}

fn amount(cell: &Cell) -> Result<Option<f64>> {
    match *cell {
        Cell::Float(None) => Ok(None),
        Cell::Float(Some(value)) if value.is_finite() && value >= 0.0 => Ok(Some(value)),
        _ => Err(Error::invalid("invalid recorded v5 step amount")),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn custody_hash_covers_every_match_column_and_distinguishes_nulls_and_types() {
        let evidence: Row = MATCH_COLUMNS
            .iter()
            .map(|&column| (column, Cell::Integer(None)))
            .collect();
        let digest = step_evidence_sha256(&evidence).unwrap();
        assert_eq!(digest.len(), 64);
        assert_eq!(step_evidence_sha256(&evidence.clone()).unwrap(), digest);
        for &column in MATCH_COLUMNS {
            let mut changed = evidence.clone();
            changed.insert(column, Cell::Integer(Some(0)));
            assert_ne!(step_evidence_sha256(&changed).unwrap(), digest, "{column}");
            changed.insert(column, Cell::Timestamp(None));
            assert_ne!(step_evidence_sha256(&changed).unwrap(), digest, "{column}");
            changed.remove(column);
            assert!(step_evidence_sha256(&changed).is_err());
        }
        let mut extra = evidence;
        extra.insert("price_version", Cell::Text(Some("other".into())));
        assert_eq!(step_evidence_sha256(&extra).unwrap(), digest);
        extra.insert("speed", Cell::Text(Some(String::new())));
        let empty = step_evidence_sha256(&extra).unwrap();
        extra.insert("speed", Cell::Text(None));
        assert_ne!(step_evidence_sha256(&extra).unwrap(), empty);
    }
}
