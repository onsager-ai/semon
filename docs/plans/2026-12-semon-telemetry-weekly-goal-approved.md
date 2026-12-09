# Semon · Telemetry weekly goal (week of 2026-12-14)

Approved plan recorded at Coase request 3cbc4675&#58;3458.

## Goal

Close unpriced and cache-unknown spend gaps to 0% unpriced tokens (from 1.81% UTC / 1.68% Shanghai) and 0 cache_unknown steps (from 250 UTC / 658 Shanghai), add 1h recurrence alert + Dec 2-9 incremental re-price (3cbc4675&#58;3216, 3218), and verify live semon-analytics-tasks/v2 sync with Ostrom (3cbc4675&#58;2999).

**Primary metric:** `unpriced_token_share_pct`

**Target:** 0%

## Acceptance cases

Complete these cases in order, following the current weekly plan:

1. **Unpriced tokens:** Reduce unpriced token share from 1.81% UTC / 1.68% Shanghai (Dec 9 04:15Z) to 0%.
2. **Unknown cache steps:** Reduce `cache_unknown_steps_today` from 250 UTC / 658 Shanghai (70.9M Opus+Sonnet tokens) to 0.
3. **Recurrence alert:** Add an alert that fires within one hour through the `inventoryWalks` path when an unpriced model or `cache_unknown > 0` occurs.
4. **Incremental re-price:** Re-price Dec 2–9 incrementally and report the seven-day average delta.
5. **Live analytics sync:** Verify that live `semon-analytics-tasks/v2` sync with Ostrom stores a v2 snapshot.

## Scope and gates

Use the existing Semon, Ostrom and git signals for evidence. Record the measured result for each case before counting it toward the goal. The five cases preserve the current goal's ordering and acceptance criteria; this plan does not change existing rollout, release, spend, review or owner holds.
