use std::collections::BTreeMap;

use semon_asi::{Clock, SystemClock, antigravity_telemetry::Rows};
use semon_sessions::{ManagedAntigravitySources, Options, ProgressControl};
use serde::{Deserialize, Serialize};

use crate::{
    Client, Failure, Hold,
    receiver::MAX_BODY_BYTES,
    sha256_hex,
    wire::{ANTIGRAVITY_TELEMETRY_VERSION, AntigravityTelemetryAck, AntigravityTimestamp},
};

const ROUTE: &str = "antigravity-telemetry";
const DAY_MS: i64 = 24 * 60 * 60 * 1000;
const CATCH_UP_MS: i64 = 2 * DAY_MS;

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub(crate) struct Cursor {
    namespace: String,
    watermark: Option<i64>,
    last_daily: Option<i64>,
    sampled_at: Option<i64>,
    runs: BTreeMap<String, ObservedRun>,
}

#[derive(Clone, Debug, Serialize, Deserialize)]
struct ObservedRun {
    digest: String,
    updated_at: i64,
}

#[derive(Clone, Copy, Debug)]
struct Cycle {
    upper: i64,
    lower: i64,
    daily: bool,
}

impl Cursor {
    fn cycle(&self, now: i64) -> Cycle {
        let upper = self
            .sampled_at
            .map_or(now, |last| now.max(last.saturating_add(1)));
        let daily = self
            .last_daily
            .is_none_or(|last| upper.saturating_sub(last) >= DAY_MS);
        let recent = upper.saturating_sub(CATCH_UP_MS);
        let lower = match self.watermark {
            Some(acked) if daily => acked.min(recent),
            Some(acked) => acked,
            None => recent,
        };
        Cycle {
            upper,
            lower,
            daily,
        }
    }

    fn changed_rows(&mut self, cycle: Cycle, rows: Rows) -> serde_json::Result<Vec<Pending>> {
        let mut pending = Vec::new();
        for mut run in rows.runs {
            let encoded = serde_json::to_vec(&run)?;
            let digest = sha256_hex(&encoded);
            let observed = self
                .runs
                .entry(run.run_id.clone())
                .or_insert_with(|| ObservedRun {
                    digest: digest.clone(),
                    // Existing history is seeded separately. Once initialized,
                    // a first observation can itself be a late source change.
                    updated_at: if self.sampled_at.is_none() {
                        run.updated_at.millis().min(cycle.upper)
                    } else {
                        cycle.upper
                    },
                });
            if observed.digest != digest {
                observed.digest = digest;
                observed.updated_at = cycle.upper;
            }
            let stamp = observed.updated_at;
            if stamp > cycle.lower || run.ended_at.is_none() {
                run.updated_at = AntigravityTimestamp::from_ms(stamp);
                pending.push(Pending {
                    stamp,
                    is_step: false,
                    json: serde_json::to_string(&run)?,
                });
            }
        }
        for step in rows.transcript_steps {
            let stamp = step.observed_at.millis();
            if stamp > cycle.lower && stamp <= cycle.upper {
                pending.push(Pending {
                    stamp,
                    is_step: true,
                    json: serde_json::to_string(&step)?,
                });
            }
        }
        pending.sort_by_key(|row| row.stamp);
        self.sampled_at = Some(cycle.upper);
        Ok(pending)
    }
}

struct Pending {
    stamp: i64,
    is_step: bool,
    json: String,
}

struct Chunk {
    watermark: AntigravityTimestamp,
    body: String,
}

fn chunk(
    remaining: &[Pending],
    cycle: Cycle,
    acknowledged: Option<i64>,
    max_bytes: usize,
) -> Result<(Chunk, usize), Failure> {
    // A UTC millisecond timestamp needs at most 24 ASCII bytes for current
    // source dates. Reserve the exact JSON framing and the maximum timestamp
    // width before selecting rows.
    let version = ANTIGRAVITY_TELEMETRY_VERSION;
    let fixed =
        format!(r#"{{"version":{version},"watermark":"","runs":[],"transcript_steps":[]}}"#);
    let mut len = fixed.len() + 30;
    let mut runs = String::new();
    let mut steps = String::new();
    let mut count = 0;
    for row in remaining {
        let array = if row.is_step { &mut steps } else { &mut runs };
        let sep = usize::from(!array.is_empty());
        len += sep + row.json.len();
        if len > max_bytes {
            break;
        }
        if sep != 0 {
            array.push(',');
        }
        array.push_str(&row.json);
        count += 1;
    }
    if count == 0 && !remaining.is_empty() {
        return Err(Failure::Remote(
            "Antigravity telemetry: one row exceeds the request limit".into(),
        ));
    }

    // A timestamp shared by two chunks belongs to the second chunk for cursor
    // purposes. Earlier acknowledgements can never skip its remaining rows.
    let watermark = remaining.get(count).map_or(cycle.upper, |next| {
        next.stamp
            .saturating_sub(1)
            .max(acknowledged.unwrap_or(cycle.lower))
    });
    let watermark = AntigravityTimestamp::from_ms(watermark);
    let stamp = String::from(watermark);
    let body = format!(
        r#"{{"version":{version},"watermark":"{stamp}","runs":[{runs}],"transcript_steps":[{steps}]}}"#
    );
    Ok((Chunk { watermark, body }, count))
}

impl Client {
    pub(crate) fn push_antigravity_telemetry(
        &mut self,
        sessions: &Options,
        sources: &ManagedAntigravitySources,
        hold: &Hold,
    ) -> Result<(), Failure> {
        let namespace = semon_sessions::local_analytics_identity(sessions)
            .analytics_namespace
            .ok_or_else(|| {
                Failure::Remote(
                    "Antigravity telemetry: initialize local analytics before pushing".into(),
                )
            })?;
        let mut cursor = self
            .state
            .antigravity
            .clone()
            .filter(|cursor| cursor.namespace == namespace)
            .unwrap_or_else(|| Cursor {
                namespace: namespace.clone(),
                ..Cursor::default()
            });
        let cycle = cursor.cycle(SystemClock.now_ms());
        let sources = sources.clone();
        let lock = hold.share();
        let control = ProgressControl {
            stop: Some(self.stop.flag()),
            on_progress: None,
        };
        let rows = self
            .stop
            .run("Antigravity telemetry", move || {
                let _lock = lock;
                sources.read_telemetry(&namespace, &control)
            })
            .map_err(Failure::Remote)?
            .ok_or(Failure::Stopped)?
            .map_err(|error| Failure::Remote(format!("Antigravity telemetry: {error}")))?;
        let pending = cursor
            .changed_rows(cycle, rows)
            .map_err(|error| Failure::Remote(error.to_string()))?;
        // Persist the assigned versions before sending. An acknowledged HTTP
        // response can be lost, so a restart must reuse the same row versions.
        self.save_antigravity_cursor(cursor.clone())?;
        let mut remaining = pending.as_slice();
        loop {
            let (chunk, count) = chunk(remaining, cycle, cursor.watermark, MAX_BODY_BYTES)?;
            let (status, body) = self.post(ROUTE, chunk.body)?;
            if status != 200 {
                return Err(Failure::Remote(format!(
                    "{ROUTE}: {status} {}",
                    body.trim()
                )));
            }
            let ack: AntigravityTelemetryAck = serde_json::from_str(&body).map_err(|error| {
                Failure::Remote(format!("{ROUTE}: invalid acknowledgement: {error}"))
            })?;
            if ack.watermark != chunk.watermark {
                return Err(Failure::Remote(format!(
                    "{ROUTE}: unexpected acknowledged watermark"
                )));
            }
            if !ack.rejected.is_empty() {
                eprintln!(
                    "semon push: {ROUTE}: receiver rejected rows {:?}",
                    ack.rejected
                );
            }
            cursor.watermark = Some(ack.watermark.millis());
            remaining = &remaining[count..];
            if remaining.is_empty() && cycle.daily {
                cursor.last_daily = Some(cycle.upper);
            }
            self.save_antigravity_cursor(cursor.clone())?;
            if remaining.is_empty() {
                return Ok(());
            }
        }
    }

    fn save_antigravity_cursor(&mut self, cursor: Cursor) -> Result<(), Failure> {
        let previous = self.state.antigravity.replace(cursor);
        if let Err(error) = self.save() {
            self.state.antigravity = previous;
            return Err(Failure::Remote(error));
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{receiver::tests::antigravity_fixture, wire::AntigravityTelemetryPush};

    fn run_at(stamp: i64) -> crate::wire::AntigravityRun {
        let mut run: crate::wire::AntigravityRun =
            serde_json::from_value(antigravity_fixture()["runs"][0].clone()).unwrap();
        run.updated_at = AntigravityTimestamp::from_ms(stamp);
        run
    }

    fn step_at(stamp: i64) -> crate::wire::AntigravityStep {
        let mut step: crate::wire::AntigravityStep =
            serde_json::from_value(antigravity_fixture()["transcript_steps"][0].clone()).unwrap();
        step.observed_at = AntigravityTimestamp::from_ms(stamp);
        step
    }

    #[test]
    fn scheduled_window_includes_recent_rows_and_recovers_after_long_outage() {
        let now = DAY_MS * 10;
        let mut cursor = Cursor {
            watermark: Some(now - 1_000),
            last_daily: Some(now - DAY_MS + 1),
            ..Cursor::default()
        };
        let rows = Rows {
            runs: vec![run_at(now - 3 * DAY_MS)],
            transcript_steps: vec![step_at(now - DAY_MS), step_at(now - 500)],
        };
        let cycle = cursor.cycle(now);
        assert!(!cycle.daily);
        let incremental = cursor.changed_rows(cycle, rows.clone()).unwrap();
        assert_eq!(
            incremental.iter().map(|row| row.stamp).collect::<Vec<_>>(),
            [now - 3 * DAY_MS, now - 500]
        );
        let cycle = cursor.cycle(now + 1);
        assert!(cycle.daily);
        assert_eq!(cycle.lower, now + 1 - CATCH_UP_MS);
        let daily = cursor.changed_rows(cycle, rows).unwrap();
        assert_eq!(
            daily.iter().map(|row| row.stamp).collect::<Vec<_>>(),
            [now - 3 * DAY_MS, now - DAY_MS, now - 500]
        );

        let mut persisted = Cursor {
            watermark: Some(now - 4 * DAY_MS),
            last_daily: Some(now - 4 * DAY_MS),
            ..Cursor::default()
        };
        let cycle = persisted.cycle(now);
        assert!(cycle.daily);
        assert_eq!(cycle.lower, now - 4 * DAY_MS);
        let rows = Rows {
            runs: Vec::new(),
            transcript_steps: vec![step_at(now - 5 * DAY_MS), step_at(now - 3 * DAY_MS)],
        };
        let recovery = persisted.changed_rows(cycle, rows).unwrap();
        assert_eq!(recovery.len(), 1);
        assert_eq!(recovery[0].stamp, now - 3 * DAY_MS);
    }

    #[test]
    fn row_versions_survive_restart_and_new_values_advance_even_with_clock_rollback() {
        let now = DAY_MS * 10;
        let run = run_at(now - 10);
        let rows = Rows {
            runs: vec![run],
            ..Rows::default()
        };
        let mut cursor = Cursor::default();
        let sent = cursor
            .changed_rows(cursor.cycle(now), rows.clone())
            .unwrap();
        assert_eq!(sent[0].stamp, now - 10);
        assert!(cursor.watermark.is_none());

        let mut cursor: Cursor =
            serde_json::from_slice(&serde_json::to_vec(&cursor).unwrap()).unwrap();
        let retry = cursor
            .changed_rows(cursor.cycle(now - DAY_MS), rows.clone())
            .unwrap();
        assert_eq!(retry[0].json, sent[0].json);
        assert!(cursor.watermark.is_none());

        let mut rows = rows;
        rows.runs[0].selected_model = Some("new-model".into());
        let changed = cursor
            .changed_rows(cursor.cycle(now - DAY_MS), rows)
            .unwrap();
        assert_eq!(changed[0].stamp, now + 2);
        assert_ne!(changed[0].json, sent[0].json);
    }

    #[test]
    fn recovery_chunks_fit_the_wire_limit_and_do_not_skip_equal_timestamps() {
        let now = DAY_MS * 10;
        let mut cursor = Cursor {
            watermark: Some(now - 3 * DAY_MS),
            last_daily: Some(now - 4 * DAY_MS),
            ..Cursor::default()
        };
        let cycle = cursor.cycle(now);
        let stamp = now - 2 * DAY_MS;
        let rows = Rows {
            runs: (0..9_000)
                .map(|i| {
                    let mut run = run_at(stamp);
                    run.run_id = format!("fixture-run-{i}");
                    run.selected_model = Some("model-".repeat(75));
                    run
                })
                .collect(),
            transcript_steps: vec![step_at(stamp)],
        };
        let pending = cursor.changed_rows(cycle, rows).unwrap();
        let (first, count) = chunk(&pending, cycle, cursor.watermark, MAX_BODY_BYTES).unwrap();
        assert!(count > 0 && count < pending.len());
        assert!(first.body.len() <= MAX_BODY_BYTES);
        let decoded: AntigravityTelemetryPush = serde_json::from_str(&first.body).unwrap();
        assert_eq!(decoded.watermark.millis(), stamp - 1);
        assert_eq!(decoded.runs.len(), count);
        assert!(decoded.is_valid());

        // A second process starting at this checkpoint can select the rest,
        // including the step whose timestamp equals the runs in the first body.
        cursor.watermark = Some(decoded.watermark.millis());
        let serialized = serde_json::to_vec(&cursor).unwrap();
        let restarted: Cursor = serde_json::from_slice(&serialized).unwrap();
        assert!(restarted.cycle(now).lower < stamp);
        let (last, count) = chunk(
            &pending[count..],
            cycle,
            restarted.watermark,
            MAX_BODY_BYTES,
        )
        .unwrap();
        let decoded: AntigravityTelemetryPush = serde_json::from_str(&last.body).unwrap();
        assert!(last.body.len() <= MAX_BODY_BYTES);
        assert_eq!(decoded.transcript_steps.len(), 1);
        assert_eq!(decoded.runs.len() + 1, count);
        assert_eq!(decoded.watermark.millis(), now);
    }
}
