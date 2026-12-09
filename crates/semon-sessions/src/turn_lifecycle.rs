//! Common observations from a committed native prefix and its separate runtime capture.
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum TurnPhase {
    Active,
    Completed,
    Aborted,
    Errored,
}

impl TurnPhase {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Aborted => "aborted",
            Self::Errored => "errored",
        }
    }

    pub(crate) fn from_str(value: &str) -> rusqlite::Result<Self> {
        match value {
            "active" => Ok(Self::Active),
            "completed" => Ok(Self::Completed),
            "aborted" => Ok(Self::Aborted),
            "errored" => Ok(Self::Errored),
            _ => Err(rusqlite::Error::InvalidQuery),
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Serialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub(crate) enum Liveness {
    #[default]
    Unavailable,
    Stopped,
    Running {
        #[serde(skip)]
        pid: Option<u32>,
        activity: Option<Activity>,
    },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum Activity {
    Working,
    Waiting,
    Idle,
}

#[derive(Clone, Debug, Serialize)]
pub(crate) struct Observation {
    pub(crate) thread_id: String,
    pub(crate) turn_id: Option<String>,
    pub(crate) kind: String,
    pub(crate) confidence: String,
    pub(crate) phase: TurnPhase,
    pub(crate) offset: u64,
    pub(crate) block: u32,
    pub(crate) start_offset: u64,
    pub(crate) evidence_offset: Option<u64>,
    pub(crate) source_generation: String,
}

pub(crate) fn read_offset(column: usize, value: i64) -> rusqlite::Result<u64> {
    u64::try_from(value).map_err(|_| rusqlite::Error::IntegralValueOutOfRange(column, value))
}

pub(crate) fn latest(
    db: &Connection,
    source: i64,
    native_id: &str,
    ledger: &crate::events::Ledger,
) -> rusqlite::Result<Option<Observation>> {
    let committed_offset = i64::try_from(ledger.offset)
        .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?;
    db.prepare_cached(
        "SELECT turn_id,kind,confidence,phase,pos,block,start_pos,evidence_pos
         FROM fact_turn_lifecycle WHERE source=?1 AND pos<?2
           AND (thread_id IS NULL OR thread_id=?3)
           AND (start_pos IS NOT NULL OR kind='invalidated')
         ORDER BY pos DESC,block DESC,occurrence DESC LIMIT 1",
    )?
    .query_row(params![source, committed_offset, native_id], |row| {
        let Some(phase) = row.get::<_, Option<String>>(3)? else {
            return Ok(None);
        };
        Ok(Some(Observation {
            thread_id: native_id.to_owned(),
            turn_id: row.get(0)?,
            kind: row.get(1)?,
            confidence: row.get(2)?,
            phase: TurnPhase::from_str(&phase)?,
            offset: read_offset(4, row.get::<_, i64>(4)?)?,
            block: row.get(5)?,
            start_offset: read_offset(6, row.get::<_, i64>(6)?)?,
            evidence_offset: row
                .get::<_, Option<i64>>(7)?
                .map(|offset| read_offset(7, offset))
                .transpose()?,
            source_generation: crate::sealed::hex(&ledger.prefix),
        }))
    })
    .optional()
    .map(Option::flatten)
}

pub(crate) fn status(
    liveness: Liveness,
    phase: Option<&TurnPhase>,
    inferred: bool,
) -> Option<&'static str> {
    use Activity::{Idle, Waiting, Working};
    use Liveness::{Running, Stopped, Unavailable};
    use TurnPhase::{Aborted, Active, Completed, Errored};

    match (liveness, phase) {
        (
            Running {
                activity: Some(Waiting),
                ..
            },
            _,
        ) => Some("wait"),
        (
            Running {
                activity: Some(Working),
                ..
            },
            _,
        ) => Some("work"),
        (_, Some(Errored)) => Some("err"),
        (
            Running {
                activity: Some(Idle),
                ..
            },
            _,
        )
        | (Running { .. }, Some(Completed | Aborted)) => Some("idle"),
        (Running { .. }, Some(Active)) => Some("work"),
        (Stopped | Unavailable, Some(Completed | Aborted)) => Some("done"),
        (Stopped, Some(Active)) if !inferred => Some("off"),
        (Stopped, _) => Some("done"),
        (Running { .. }, None) => Some("off"),
        (Unavailable, _) => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn running_and_a_terminal_turn_can_coexist() {
        let running = Liveness::Running {
            pid: Some(42),
            activity: None,
        };
        assert_eq!(
            status(running, Some(&TurnPhase::Active), false),
            Some("work")
        );
        assert_eq!(
            status(running, Some(&TurnPhase::Completed), false),
            Some("idle")
        );
        assert_eq!(
            status(running, Some(&TurnPhase::Errored), false),
            Some("err")
        );
        assert_eq!(
            status(
                Liveness::Running {
                    pid: Some(42),
                    activity: Some(Activity::Waiting)
                },
                Some(&TurnPhase::Completed),
                true,
            ),
            Some("wait"),
        );
    }

    #[test]
    fn missing_liveness_does_not_turn_an_open_log_into_live_work() {
        assert_eq!(status(Liveness::Stopped, None, false), Some("done"));
        assert_eq!(
            status(Liveness::Unavailable, Some(&TurnPhase::Active), false),
            None
        );
        assert_eq!(
            status(Liveness::Stopped, Some(&TurnPhase::Active), false),
            Some("off")
        );
        assert_eq!(
            status(Liveness::Stopped, Some(&TurnPhase::Active), true),
            Some("done")
        );
        assert_eq!(
            status(Liveness::Unavailable, Some(&TurnPhase::Aborted), false),
            Some("done")
        );
    }
}
