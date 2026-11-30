//! Correlate origin-local gateway evidence with already admitted response steps.
use std::{cell::OnceCell, collections::BTreeSet, path::Path};

use rusqlite::{OptionalExtension, params};
use semon_asi::input::{AdmittedSession, Model, PriceEvidence, RecordedCost, UsageOwner};

use super::{Member, WarehouseAnalyticsInput};
use crate::{
    events::{
        BillingUsage,
        session_activity::{ActivityStep, ActivityStepId},
        store,
    },
    magpie::{Evidence, Execution, Match},
    pricing::{self, StepCost},
};

type ResponsePairs = BTreeSet<(String, String)>;

pub(super) struct Valuation {
    pub(super) evidence: Evidence,
    ambiguous_codex: OnceCell<ResponsePairs>,
}

impl Valuation {
    pub(super) fn open(index: &Path) -> rusqlite::Result<Option<Self>> {
        Ok(Evidence::open(index)
            .map_err(|error| rusqlite::Error::ToSqlConversionFailure(Box::new(error)))?
            .map(|evidence| Self {
                evidence,
                ambiguous_codex: OnceCell::new(),
            }))
    }

    pub(super) fn apply(
        &self,
        input: &WarehouseAnalyticsInput,
        members: &[Member],
        native_steps: &[ActivityStep],
        session: &mut AdmittedSession,
    ) -> rusqlite::Result<()> {
        let mut used_catalog = BTreeSet::new();
        for (native, step) in native_steps.iter().zip(&mut session.steps) {
            if step.usage_owner != UsageOwner::Exclusive
                || step.timestamp.is_none_or(|ts| ts < self.evidence.cutoff_ms)
            {
                continue;
            }
            let member = members
                .iter()
                .find(|member| member.path == native.position.source)
                .ok_or(rusqlite::Error::InvalidQuery)?;
            // Gateway-only requested routes have no native list valuation,
            // even if the response carries no join identity or feed match.
            if native.model.as_deref().is_some_and(magpie_only_route) {
                clear_cost(&mut step.cost);
            }
            let offset = native.position.offset;
            let (native_session, response) = match &native.id {
                ActivityStepId::Claude(response) => {
                    let Some(native_session) = claude_session(input, member, offset, response)?
                    else {
                        continue;
                    };
                    (native_session, response)
                }
                ActivityStepId::Codex([_, session, _, response]) => (session.clone(), response),
            };
            let matched = self.evidence.lookup(&native_session, response)?;
            if matches!(matched, Match::Unseen) {
                continue;
            }
            // A gateway match with insufficient evidence cannot inherit the
            // requested alias's reference price. This also withdraws a
            // previously evidenced estimate on a feed tombstone.
            clear_cost(&mut step.cost);
            let Match::Executed(execution, evidence) = matched else {
                continue;
            };
            let Some(billing) = scope(&execution, &step.billing) else {
                continue;
            };
            if !self.unique_native(input, member, native, &native_session, response)? {
                continue;
            }
            let provider = execution.catalog.provider;
            let model = execution.catalog.model;
            let Some(cost) =
                pricing::verified_execution_cost(&input.table, &provider, &model, &billing)
            else {
                continue;
            };
            let catalog_version = format!(
                "magpie-list:models.dev:{}:{}",
                input.table.fingerprint, execution.catalog.mapping
            );
            step.model = Model {
                key: format!("models.dev/{provider}/{model}"),
                name: model.clone(),
                provider: Some(provider.clone()),
            };
            let at = execution.at_ns.div_euclid(1_000_000);
            let speed = billing.speed.as_deref().unwrap_or("standard");
            let version = format!("{catalog_version}:v1:{at}:{}:{speed}", execution.tier);
            step.cost = recorded_cost(version, cost, evidence);
            used_catalog.insert((provider, model, catalog_version));
        }
        if !used_catalog.is_empty() {
            let catalog = &session.prices;
            let rates = used_catalog
                .into_iter()
                .flat_map(|(provider, model, version)| {
                    catalog
                        .iter()
                        .filter(move |rate| rate.provider == provider && rate.model == model)
                        .map(move |rate| {
                            let mut rate = rate.clone();
                            rate.price_version.clone_from(&version);
                            rate
                        })
                })
                .collect::<Vec<_>>();
            session.prices.extend(rates);
            session.versions.price.push_str("+magpie-list:models.dev");
        }
        Ok(())
    }

    fn unique_native(
        &self,
        input: &WarehouseAnalyticsInput,
        member: &Member,
        native: &ActivityStep,
        session: &str,
        response: &str,
    ) -> rusqlite::Result<bool> {
        match &native.id {
            ActivityStepId::Claude(_) => input
                .connection
                .prepare_cached(
                    "SELECT NOT EXISTS(
                   SELECT 1 FROM fact_usage_observation u
                   JOIN warehouse_current c USING(source)
                   JOIN warehouse_source w USING(source)
                   JOIN fact_session_observation s ON s.source=u.source AND s.pos=u.pos
                     AND s.block=u.block AND s.kind='session-id'
                   JOIN fact_record r ON r.source=u.source AND r.pos=u.pos
                     AND r.block=u.block AND r.kind='assistant' AND r.message_id=u.message_id
                   WHERE u.kind='per_response' AND u.item=0 AND u.message_id=?1 AND s.native_id=?2
                     AND u.source<>?3 AND w.origin=?4 AND u.ts>=?5 AND w.harness='claude'
                 )",
                )?
                .query_row(
                    params![
                        response,
                        session,
                        member.source,
                        input.storage_namespace.binding(),
                        self.evidence.cutoff_ms
                    ],
                    |row| row.get(0),
                ),
            ActivityStepId::Codex(identity) => {
                // Read the original normalized per-response categories. The
                // general ASI Codex projection does not carry cache writes.
                let complete = store::warehouse_codex_response_has_complete_tokens(
                    &input.connection,
                    &member.path,
                    &member.ledger,
                    native.position.offset,
                    identity,
                )?;
                Ok(complete
                    && !self
                        .ambiguous_codex(input)?
                        .contains(&(session.to_owned(), response.to_owned())))
            }
        }
    }

    fn ambiguous_codex(&self, input: &WarehouseAnalyticsInput) -> rusqlite::Result<&ResponsePairs> {
        if let Some(pairs) = self.ambiguous_codex.get() {
            return Ok(pairs);
        }
        // Compute once per stable warehouse snapshot. IDs are taken from the
        // accepted four-part native identity, including across physical logs.
        let mut stmt = input.connection.prepare(
            "SELECT json_extract(u.message_id,'$[1]'),json_extract(u.message_id,'$[3]')
             FROM warehouse_current c
             JOIN warehouse_source w USING(source)
             CROSS JOIN fact_usage_observation u USING(source)
             WHERE w.origin=?1 AND w.harness='codex' AND u.kind='accepted_response'
               AND u.accepted AND u.ts>=?2 AND u.item=0
             GROUP BY 1,2 HAVING count(*)>1",
        )?;
        let pairs = stmt
            .query_map(
                params![input.storage_namespace.binding(), self.evidence.cutoff_ms],
                |row| Ok((row.get(0)?, row.get(1)?)),
            )?
            .collect::<rusqlite::Result<_>>()?;
        Ok(self.ambiguous_codex.get_or_init(|| pairs))
    }
}

fn claude_session(
    input: &WarehouseAnalyticsInput,
    member: &Member,
    offset: u64,
    response: &str,
) -> rusqlite::Result<Option<String>> {
    input
        .connection
        .prepare_cached(
            "SELECT s.native_id FROM fact_session_observation s
         JOIN fact_record r USING(source,pos,block)
         WHERE s.source=?1 AND s.pos=?2 AND s.block=0 AND s.kind='session-id'
           AND r.kind='assistant' AND r.message_id=?3",
        )?
        .query_row(
            params![
                member.source,
                i64::try_from(offset).map_err(|_| rusqlite::Error::InvalidQuery)?,
                response
            ],
            |row| row.get(0),
        )
        .optional()
}

fn scope(execution: &Execution, native: &semon_asi::input::BillingUsage) -> Option<BillingUsage> {
    // Both sides must cover the same response, including all consumed rate
    // categories. Magpie does not attest a server-tool charge.
    if execution.input != native.input_tokens
        || execution.output != native.output_tokens
        || execution.cache_read != native.cache_read_tokens
        || execution.cache_write_5m != native.cache_write_5m_tokens
        || execution.cache_write_1h != native.cache_write_1h_tokens
        || (native.split_unknown && execution.cache_write_5m != 0)
        || native.web_search_requests != 0
    {
        return None;
    }
    let speed =
        match (execution.catalog.provider.as_str(), execution.tier.as_str()) {
            ("anthropic", "standard") => {
                if native
                    .service_tier
                    .as_deref()
                    .is_some_and(|tier| tier != "standard")
                {
                    return None;
                }
                match native.speed.as_deref()? {
                    "standard" => None,
                    "fast" => Some("fast"),
                    _ => return None,
                }
            }
            ("openai", tier @ ("priority" | "default" | "standard")) => {
                let speed = (tier == "priority").then_some("fast");
                if native.speed.as_deref().is_some_and(|native| {
                    Some(native) != speed && !(native == "standard" && speed.is_none())
                }) || native.service_tier.as_deref().is_some_and(|native| {
                    !matches!(native, "standard" | "default") && native != tier
                }) {
                    return None;
                }
                speed
            }
            _ => return None,
        };
    Some(BillingUsage {
        input: execution.input,
        output: execution.output,
        cache_read: execution.cache_read,
        cache_write_5m: execution.cache_write_5m,
        cache_write_1h: execution.cache_write_1h,
        prompt_size: execution
            .input
            .checked_add(execution.cache_read)?
            .checked_add(execution.cache_write_5m)?
            .checked_add(execution.cache_write_1h)?,
        speed: speed.map(str::to_owned),
        service_tier: Some(execution.tier.clone()),
        timestamp: Some(execution.at_ns.div_euclid(1_000_000)),
        ..Default::default()
    })
}

fn magpie_only_route(model: &str) -> bool {
    ["onsager/auto/", "group/auto-", "auto/"]
        .iter()
        .any(|prefix| model.starts_with(prefix))
        || pricing::gateway_billing_only(model)
}

fn clear_cost(cost: &mut RecordedCost) {
    cost.usd_est = None;
    cost.components.clear();
    cost.evidence = None;
}

fn recorded_cost(price_version: String, cost: StepCost, evidence: PriceEvidence) -> RecordedCost {
    RecordedCost {
        usd_est: cost.list,
        price_version,
        evidence: Some(evidence),
        components: [
            ("input", cost.fresh_input),
            ("cache_read", cost.cache_read),
            ("cache_write", cost.cache_write),
            ("output", cost.output),
        ]
        .into_iter()
        .filter_map(|(kind, value)| value.map(|value| (kind.into(), value)))
        .collect(),
    }
}
