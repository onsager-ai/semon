//! Prefix-qualified native causal inputs for the selected-record adapter.
use super::{
    Address, Availability, COMMITTED_PREFIX, CONTINUATIONS, Direction, MEMBER_PAGE, MEMBERS,
    Position, ReadError, SessionSourceRef, Source, TOOL_RESULTS, committed_prefix,
    continuation_bounds, decode, index, position, raw_stat, relative, stable_or_grown,
};
use rusqlite::{Connection, OptionalExtension, named_params, params};
use std::{collections::BTreeMap, path::Path};

const BOUNDARY: &str = include_str!("causal_boundary.sql");
const PRECEDING_TIME: &str = "SELECT ts FROM fact_record WHERE source=?1 AND pos<?2
    AND ts IS NOT NULL AND NOT gap ORDER BY pos DESC LIMIT 1";
const SIGNALS_AT: &str = "SELECT payload FROM warehouse_signal WHERE source=?1 AND pos=?2
    AND revision<=?3 AND (retired_revision IS NULL OR retired_revision>?3) ORDER BY seq LIMIT 129";
const CALLS_AT: &str = "SELECT c.block,c.tool,c.call_id,EXISTS (
        SELECT 1 FROM fact_operation o INDEXED BY operation_parent
        WHERE o.source=c.source AND o.call_pos=c.pos AND o.call_block=c.block AND o.pos<?3
    ), (SELECT count(*) FROM fact_tool_call a
        WHERE a.source=c.source AND a.pos=c.pos AND a.block=c.block)=1
       AND (SELECT count(*) FROM fact_tool_call a INDEXED BY tool_call_identity
        WHERE a.source=c.source AND a.call_id=c.call_id AND a.pos<?3)=1, c.flags
    FROM fact_tool_call c WHERE c.source=?1 AND c.pos=?2 AND NOT EXISTS (
        SELECT 1 FROM fact_tool_result r INDEXED BY tool_result_identity
        WHERE r.source=c.source AND r.call_id=c.call_id AND r.pos<?3
          AND r.call_pos=c.pos AND r.call_block=c.block AND r.kind='yield_poll_wrapper'
    )
    ORDER BY c.block,c.occurrence LIMIT 129";
const POLLS_AT: &str = "SELECT pos FROM fact_tool_result INDEXED BY tool_result_identity
    WHERE source=?1 AND call_id=?2 AND call_pos=?3 AND call_block=?4 AND pos<?5 AND kind='yield_poll'
    ORDER BY pos,block,occurrence LIMIT ?6";
const OPERATION_AT: &str = "SELECT call_pos,ok FROM fact_operation
    WHERE source=?1 AND pos=?2 AND block=?3 ORDER BY occurrence LIMIT 1";

// These are metadata lookups inside one committed native log prefix. Read the
// notification summary and launch label separately through the native reader.
const BACKGROUND_END: &str = "SELECT pos,occurrence,ts,name,flags FROM fact_subagent_event
    WHERE source=?1 AND pos>?2 AND pos<?3 AND kind='tn' AND id=?4
      AND name NOT IN ('running','started') ORDER BY pos,block,occurrence LIMIT 1";
const BACKGROUND_CALLS_ENDING_AT: &str = "SELECT n.id,c.pos,c.block,c.ts,n.occurrence
    FROM fact_subagent_event n
    JOIN fact_tool_call c INDEXED BY tool_call_identity ON c.source=n.source AND c.call_id=n.id
    WHERE n.source=?1 AND n.pos=?2 AND n.kind='tn' AND n.name NOT IN ('running','started')
      AND c.pos<n.pos AND c.flags & ?4<>0
      AND (SELECT count(*) FROM fact_tool_call a INDEXED BY tool_call_identity
           WHERE a.source=c.source AND a.call_id=c.call_id AND a.pos<?3)=1
    ORDER BY n.occurrence LIMIT 129";

#[derive(Debug, Default)]
pub(in super::super) struct Context {
    pub(in super::super) turn: Option<TurnStart>,
    pub(in super::super) signals: Vec<SignalSlot>,
    pub(in super::super) calls: Vec<CallSlot>,
    pub(super) background_ends: Vec<BackgroundFinish>,
}

impl Context {
    pub(super) fn background_bodies(&self) -> impl Iterator<Item = u64> + '_ {
        self.calls
            .iter()
            .filter_map(|call| call.background_end.as_ref().map(|end| end.offset))
            .chain(self.background_ends.iter().map(|finish| finish.launch))
    }
}

#[derive(Debug, PartialEq, Eq)]
pub(in super::super) struct TurnStart {
    pub(in super::super) id: String,
    pub(in super::super) address: Address,
    pub(in super::super) handoff: bool,
    pub(super) head: bool,
    pub(super) position: Position,
}

struct Boundary {
    position: Position,
    start: Option<TurnStart>,
}

/// Resolve the same component boundary for a page and for a direct evidence
/// read. All member receipts are from the selected view. Keep just one winning
/// boundary per requested position while walking members in keyset batches.
#[allow(clippy::too_many_arguments)]
pub(super) fn turns(
    db: &Connection,
    source: &Source<'_>,
    key: &str,
    harness: &str,
    component: i64,
    view: i64,
    targets: impl Iterator<Item = Position>,
) -> Result<BTreeMap<Position, Option<TurnStart>>, ReadError> {
    let mut search = TurnSearch::new(db, targets)?;
    if search.winners.is_empty() {
        return Ok(BTreeMap::new());
    }

    let mut members = db.prepare_cached(MEMBERS).map_err(index)?;
    let mut prefix = db.prepare_cached(COMMITTED_PREFIX).map_err(index)?;
    let mut continuations = db.prepare_cached(CONTINUATIONS).map_err(index)?;
    let mut launch = db
        .prepare_cached(include_str!("launch_boundary.sql"))
        .map_err(index)?;
    let mut graph = super::super::parents::Parents::new(db)?;
    let mut after = 0;
    loop {
        let mut rows = members
            .query(params![
                component,
                source.namespace.binding(),
                harness,
                after,
                MEMBER_PAGE
            ])
            .map_err(index)?;
        let mut count = 0;
        while let Some(row) = rows.next().map_err(index)? {
            count += 1;
            let id = row.get(0).map_err(index)?;
            after = id;
            let carrier: String = row.get(2).map_err(index)?;
            let native_id: String = row.get(4).map_err(index)?;
            let end =
                i64::try_from(committed_prefix(&mut prefix, id, view)?.offset).map_err(index)?;
            let predecessors =
                continuation_bounds(&mut continuations, &mut prefix, id, component, view)?;
            let claude_child = harness == "claude" && !row.get::<_, bool>(8).map_err(index)?;
            let native_parent = if claude_child {
                graph
                    .parent(id)?
                    .filter(|edge| edge.method == "native")
                    .map(|edge| edge.source)
            } else {
                None
            };
            let launch_at = if harness == "codex" || native_parent.is_some() {
                launch
                    .query_row(
                        params![id, end, source.namespace.binding(), native_parent],
                        |row| {
                            Ok((
                                row.get::<_, String>(0)?,
                                row.get::<_, String>(1)?,
                                row.get::<_, Option<i64>>(2)?,
                                row.get::<_, i64>(3)?,
                                row.get::<_, String>(4)?,
                            ))
                        },
                    )
                    .optional()
                    .map_err(index)?
            } else {
                None
            };
            let launch_at = if let Some((carrier, ledger, at, parent, parent_harness)) = launch_at {
                let current = decode(&ledger)?;
                if matches!(source.availability(&parent_harness, &carrier)?, Availability::Expected(Some(stat))
                    if stable_or_grown(&current.stat, &stat) && raw_stat(Path::new(&carrier))
                        .is_ok_and(|actual| stable_or_grown(&stat, &actual)))
                    && prefix
                        .query_row(params![parent, view], |row| row.get::<_, String>(0))
                        .optional()
                        .map_err(index)?
                        .is_some()
                {
                    Some(at)
                } else {
                    None
                }
            } else {
                None
            };
            let path = relative(source.options, harness, &carrier).ok_or(ReadError::Restart)?;
            search.consider(
                key,
                harness,
                BoundaryMember {
                    id,
                    end,
                    predecessors: &predecessors,
                    launch_at,
                    native_id: &native_id,
                    path,
                },
            )?;
        }
        if count < MEMBER_PAGE {
            break;
        }
    }
    Ok(search.finish())
}

pub(super) struct BoundaryMember<'a> {
    pub(super) id: i64,
    pub(super) end: i64,
    pub(super) predecessors: &'a str,
    pub(super) launch_at: Option<Option<i64>>,
    pub(super) native_id: &'a str,
    pub(super) path: &'a str,
}

pub(super) struct TurnSearch<'a> {
    boundary: rusqlite::CachedStatement<'a>,
    winners: BTreeMap<Position, (Position, Option<Boundary>)>,
}

impl<'a> TurnSearch<'a> {
    pub(super) fn new(
        db: &'a Connection,
        targets: impl Iterator<Item = Position>,
    ) -> Result<Self, ReadError> {
        let mut previous = db.prepare_cached(PRECEDING_TIME).map_err(index)?;
        let mut winners: BTreeMap<_, (_, Option<Boundary>)> = BTreeMap::new();
        for target in targets {
            let mut ordered = target;
            if ordered.time == i64::MIN {
                ordered.time = previous
                    .query_row(params![target.source, target.offset], |row| row.get(0))
                    .optional()
                    .map_err(index)?
                    .unwrap_or(i64::MIN);
            }
            winners.insert(target, (ordered, None));
        }
        Ok(Self {
            boundary: db.prepare_cached(BOUNDARY).map_err(index)?,
            winners,
        })
    }

    pub(super) fn consider(
        &mut self,
        key: &str,
        harness: &str,
        member: BoundaryMember<'_>,
    ) -> Result<(), ReadError> {
        let BoundaryMember {
            id,
            end,
            predecessors,
            launch_at,
            native_id,
            path,
        } = member;
        for (at, winner) in self.winners.values_mut() {
            let (time, pos, _, _) = Direction::Forward.frontier(Some(*at), id);
            let matched = self.boundary
                .query_row(
                    named_params! {
                        ":source": id, ":end": end, ":predecessors": predecessors,
                        ":time": time, ":pos": pos, ":head": launch_at == Some(None), ":progress": crate::events::AGM_PROGRESS,
                    },
                    |row| {
                        Ok((
                            Position {
                                time: row.get(0)?,
                                source: id,
                                offset: row.get(1)?,
                                block: row.get(2)?,
                                occurrence: row.get(3)?,
                            },
                            row.get::<_, Option<String>>(4)?,
                            row.get(5)?,
                            row.get::<_, Option<String>>(6)?,
                        ))
                    },
                )
                .optional()
                .map_err(index)?;
            let Some((position, kind, occurrence, correlation)) = matched else {
                continue;
            };
            if winner
                .as_ref()
                .is_some_and(|current| current.position >= position)
            {
                continue;
            }
            let start = if let Some(kind) = kind {
                let offset = u64::try_from(position.offset).map_err(index)?;
                let launch = kind == "launch"
                    || (kind == "user" && launch_at == Some(Some(position.offset)));
                let relay = kind == "relay";
                let id = if launch {
                    crate::model::spawn_turn_id(harness, key)
                } else if relay {
                    crate::model::incoming_relay_turn_id(correlation.as_deref(), native_id, offset)
                } else {
                    prompt_id(key, native_id, offset, &kind)
                };
                Some(TurnStart {
                    id,
                    position,
                    handoff: launch || relay,
                    head: kind == "launch",
                    address: Address {
                        path: path.to_owned(),
                        offset,
                        block: 0,
                        occurrence,
                    },
                })
            } else {
                None
            };
            *winner = Some(Boundary { position, start });
        }
        Ok(())
    }

    pub(super) fn finish(self) -> BTreeMap<Position, Option<TurnStart>> {
        self.winners
            .into_iter()
            .map(|(target, (_, winner))| (target, winner.and_then(|boundary| boundary.start)))
            .collect()
    }
}

pub(super) fn prompt_id(key: &str, native_id: &str, offset: u64, kind: &str) -> String {
    if kind == "ask" {
        crate::model::ask_id(native_id, offset)
    } else {
        crate::model::native_turn_id(key, native_id, offset)
    }
}

#[derive(Debug)]
pub(in super::super) struct SignalSlot {
    pub(in super::super) id: String,
    pub(in super::super) signal: crate::events::Signal,
}

#[derive(Debug)]
pub(in super::super) struct CallSlot {
    pub(in super::super) id: String,
    pub(in super::super) tool: String,
    pub(in super::super) block: u32,
    pub(in super::super) replies: Vec<CallReply>,
    pub(super) yield_started: Option<u64>,
    pub(super) yield_open: bool,
    pub(super) polls: Vec<u64>,
    pub(super) polls_cut: bool,
    pub(super) qualified: bool,
    pub(super) background: bool,
    pub(super) background_end: Option<BackgroundEnd>,
}

#[derive(Debug)]
pub(in super::super) struct CallReply {
    pub(super) reply: crate::events::Reply,
    pub(super) kind: String,
    pub(super) denial: Option<String>,
    pub(super) protocol_ok: Option<bool>,
    pub(super) exit_code: Option<i64>,
}

#[derive(Debug)]
pub(super) struct BackgroundEnd {
    pub(super) offset: u64,
    pub(super) occurrence: u32,
    pub(super) at: Option<i64>,
    pub(super) status: String,
    pub(super) failed: bool,
}

#[derive(Debug)]
pub(super) struct BackgroundFinish {
    pub(super) id: String,
    pub(super) launch: u64,
    pub(super) block: u32,
    pub(super) start: Option<i64>,
    pub(super) end: BackgroundEnd,
}

fn background_end(
    db: &Connection,
    source: i64,
    launch: i64,
    end: i64,
    id: &str,
) -> Result<Option<BackgroundEnd>, ReadError> {
    db.prepare_cached(BACKGROUND_END)
        .map_err(index)?
        .query_row(params![source, launch, end, id], |row| {
            let offset: i64 = row.get(0)?;
            Ok(BackgroundEnd {
                offset: u64::try_from(offset)
                    .map_err(|_| rusqlite::Error::IntegralValueOutOfRange(0, offset))?,
                occurrence: row.get(1)?,
                at: row.get(2)?,
                status: row.get(3)?,
                failed: row.get::<_, u8>(4)? & crate::events::BACKGROUND_FAILED != 0,
            })
        })
        .optional()
        .map_err(index)
}

fn background_finishes(
    db: &Connection,
    at: Position,
    end: i64,
) -> Result<Vec<BackgroundFinish>, ReadError> {
    let mut query = db
        .prepare_cached(BACKGROUND_CALLS_ENDING_AT)
        .map_err(index)?;
    let mut rows = query
        .query(params![
            at.source,
            at.offset,
            end,
            crate::events::BACKGROUND
        ])
        .map_err(index)?;
    let mut finishes = Vec::new();
    let mut examined = 0;
    while let Some(row) = rows.next().map_err(index)? {
        if examined == 128 {
            return Err(index("Selected background notification budget exhausted"));
        }
        examined += 1;
        let id: String = row.get(0).map_err(index)?;
        let launch: i64 = row.get(1).map_err(index)?;
        let occurrence: u32 = row.get(4).map_err(index)?;
        if let Some(notification) = background_end(db, at.source, launch, end, &id)?
            && notification.offset == u64::try_from(at.offset).map_err(index)?
            && notification.occurrence == occurrence
        {
            finishes.push(BackgroundFinish {
                id,
                launch: u64::try_from(launch).map_err(index)?,
                block: row.get(2).map_err(index)?,
                start: row.get(3).map_err(index)?,
                end: notification,
            });
        }
    }
    Ok(finishes)
}

impl CallSlot {
    pub(super) fn display_offsets(&self) -> impl Iterator<Item = u64> {
        self.yield_started
            .into_iter()
            .chain(self.polls.iter().copied())
            .chain(self.display_reply().map(|reply| reply.o))
    }

    pub(in super::super) fn display_reply(&self) -> Option<&crate::events::Reply> {
        self.replies
            .iter()
            .rev()
            .map(|result| &result.reply)
            .find(|reply| reply.f & crate::events::ACK == 0)
    }

    pub(super) fn outcome(&self) -> Option<bool> {
        self.replies
            .iter()
            .rev()
            .find(|result| result.reply.f & (crate::events::ACK | crate::events::UNKNOWN) == 0)
            .map(|result| !result.reply.e)
    }
}

#[derive(Clone, Copy, Debug)]
pub(in super::super) struct Operation {
    pub(in super::super) parent: u64,
    pub(super) ok: Option<bool>,
}

pub(super) struct Inputs {
    signals: Vec<crate::events::Signal>,
    calls: Vec<CallSlot>,
    operation: Option<Operation>,
    background_ends: Vec<BackgroundFinish>,
}

impl Inputs {
    pub(super) fn has_background_finish(&self) -> bool {
        !self.background_ends.is_empty()
    }

    pub(super) fn operation(&self) -> Option<Operation> {
        self.operation
    }

    pub(super) fn load(
        db: &Connection,
        reference: &SessionSourceRef,
        at: Position,
        revision: i64,
        transcript: bool,
    ) -> Result<Self, ReadError> {
        let mut signal_query = db.prepare_cached(SIGNALS_AT).map_err(index)?;
        let mut signal_rows = signal_query
            .query(params![at.source, at.offset, revision])
            .map_err(index)?;
        let mut signals = Vec::new();
        while let Some(row) = signal_rows.next().map_err(index)? {
            let text: String = row.get(0).map_err(index)?;
            signals.push(serde_json::from_str(&text).map_err(index)?);
        }
        if signals.len() > 128 {
            return Err(index("Selected signal budget exhausted"));
        }
        let mut calls_query = db.prepare_cached(CALLS_AT).map_err(index)?;
        let end = i64::try_from(reference.offset).map_err(index)?;
        let mut call_rows = calls_query
            .query(params![at.source, at.offset, end])
            .map_err(index)?;
        let mut result_query = db.prepare_cached(TOOL_RESULTS).map_err(index)?;
        let mut calls = Vec::new();
        let mut examined = 0;
        while let Some(row) = call_rows.next().map_err(index)? {
            if examined == 128 {
                return Err(index("Selected native call budget exhausted"));
            }
            examined += 1;
            let block: u32 = row.get(0).map_err(index)?;
            let tool: Option<String> = row.get(1).map_err(index)?;
            let id: Option<String> = row.get(2).map_err(index)?;
            let (Some(tool), Some(id)) = (tool, id) else {
                continue;
            };
            let mut result_rows = result_query
                .query(params![at.source, at.offset, block, end, 129,])
                .map_err(index)?;
            let mut replies = Vec::new();
            let mut yield_started = None;
            let mut yield_closed = false;
            while let Some(row) = result_rows.next().map_err(index)? {
                if replies.len() == 128 {
                    return Err(index("Selected reply budget exhausted"));
                }
                let (reply, _) = position(row, at.source).map_err(index)?;
                let offset = u64::try_from(reply.offset).map_err(index)?;
                let kind: String = row.get(4).map_err(index)?;
                match kind.as_str() {
                    "yield_started" => yield_started = Some(offset),
                    "yield_closed" => yield_closed = true,
                    _ => (),
                }
                replies.push(CallReply {
                    reply: crate::events::Reply {
                        o: offset,
                        b: u32::try_from(reply.block).map_err(index)?,
                        t: row.get(5).map_err(index)?,
                        e: row.get(6).map_err(index)?,
                        f: row.get(7).map_err(index)?,
                        m: row.get(8).map_err(index)?,
                    },
                    kind,
                    denial: row.get(9).map_err(index)?,
                    protocol_ok: row.get(10).map_err(index)?,
                    exit_code: row.get(11).map_err(index)?,
                });
            }
            let mut polls = Vec::new();
            let mut polls_cut = false;
            if yield_started.is_some() {
                let mut statement = db.prepare_cached(POLLS_AT).map_err(index)?;
                let mut rows = statement
                    .query(params![
                        at.source,
                        id,
                        at.offset,
                        block,
                        end,
                        (crate::events::POLLS_MAX + 1) as i64
                    ])
                    .map_err(index)?;
                while let Some(row) = rows.next().map_err(index)? {
                    if polls.len() == crate::events::POLLS_MAX {
                        polls_cut = true;
                        break;
                    }
                    polls.push(u64::try_from(row.get::<_, i64>(0).map_err(index)?).map_err(index)?);
                }
            }
            let qualified = row.get(4).map_err(index)?;
            let background =
                transcript && row.get::<_, u8>(5).map_err(index)? & crate::events::BACKGROUND != 0;
            let background_end = if background && qualified {
                background_end(db, at.source, at.offset, end, &id)?
            } else {
                None
            };
            let call = CallSlot {
                id,
                tool,
                block,
                replies,
                yield_started,
                yield_open: yield_started.is_some() && !yield_closed,
                polls,
                polls_cut,
                qualified,
                background,
                background_end,
            };
            let has_operations: bool = row.get(3).map_err(index)?;
            if !has_operations
                || call.outcome() == Some(false)
                || (call.display_reply().is_none() && call.qualified)
            {
                calls.push(call);
            }
        }
        let operation = db
            .prepare_cached(OPERATION_AT)
            .map_err(index)?
            .query_row(params![at.source, at.offset, at.block], |row| {
                Ok((row.get::<_, i64>(0)?, row.get(1)?))
            })
            .optional()
            .map_err(index)?
            .map(|(parent, ok)| {
                Ok::<_, ReadError>(Operation {
                    parent: u64::try_from(parent).map_err(index)?,
                    ok,
                })
            })
            .transpose()?;
        Ok(Self {
            signals,
            calls,
            operation,
            background_ends: if transcript {
                background_finishes(db, at, end)?
            } else {
                Vec::new()
            },
        })
    }

    pub(super) fn render(
        self,
        source: &Source<'_>,
        key: &str,
        reference: &SessionSourceRef,
        event_id: Option<&str>,
        turn: Option<TurnStart>,
    ) -> Context {
        let signals = self
            .signals
            .into_iter()
            .map(|signal| {
                let id = crate::transcript_range::native_entry_id(
                    source.namespace.as_str(),
                    key,
                    reference,
                    (signal.o, 0),
                    "signal",
                    event_id,
                    Some(signal.k),
                );
                SignalSlot { id, signal }
            })
            .collect();
        Context {
            turn,
            signals,
            calls: self.calls,
            background_ends: self.background_ends,
        }
    }
}
