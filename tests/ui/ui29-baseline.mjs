// Non-gating UI-29 baseline observations for the pinned Semon fixture.
// The shared assertion helper is pinned at onsager-ai/onsager#38, commit
// a9ab6c769af84677d47409ff3aa507e4532c70b; see its upstream MIT notice.
import fs from 'node:fs';
import path from 'node:path';
import { assertAnalyticsBreakdowns } from './shared/analytics-a9ab6c7.mjs';
import { ENV, served, pickFilter, launch } from './lib.mjs';

const helperVersion = 'onsager-ai/onsager@a9ab6c769af84677d47409ff3aa507e4532c70b';
const productSha = process.env.GITHUB_SHA ?? 'local-unpinned';
const reportPath = path.join(ENV.out, 'ui29-baseline.json');
const charts = [
  {
    id: 'agent-hours',
    selector: '.analytics-panel:has(svg[aria-label^="Agent-hours "])',
    dimension: 'harness',
  },
  {
    id: 'daily-cost',
    selector:
      '.analytics-panel:has(svg[aria-label="API-equivalent cost per day, stacked by harness"])',
    dimension: 'harness',
  },
];

const result = {
  schema: 'semon.ui29-baseline.v1',
  helperVersion,
  productSha,
  fixture: 'synthetic sample; test-clock',
  route: '/analytics',
  charts: [],
  metrics: [],
  existingDrillDown: {},
};

let browser;
let page;
try {
  browser = await launch();
  page = await served(browser, { size: 'desktop', path: '/analytics' });
  await page.waitForFunction(
    () =>
      document.querySelector('.analytics-metrics[data-analytics-ready]')?.dataset.query ===
      'range=7d',
  );
  result.metrics = await page.locator('.analytics-metric').evaluateAll((nodes) =>
    nodes
      .filter((node) =>
        ['Agent-hours', 'Cost, last 7 UTC days'].includes(
          node.querySelector('.label')?.textContent.trim(),
        ),
      )
      .map((node) => ({
        id: node.querySelector('.label')?.textContent.trim(),
        value: node.querySelector('.value')?.textContent.trim() ?? '',
        comparisonCopy: node.querySelector('.note')?.textContent.trim() ?? '',
        signedDeltaLead: node.querySelector('.note > span')?.textContent.trim() ?? null,
      })),
  );

  for (const chart of charts) {
    const observed = await page.locator(chart.selector).evaluateAll((nodes) =>
      nodes.map((node) => ({
        heading: node.querySelector('h2')?.textContent.trim() ?? '',
        svgLabel: node.querySelector('svg')?.getAttribute('aria-label') ?? null,
        populatedCopy: node.querySelector('.panel-sub')?.textContent.trim() ?? null,
        segmentCount: node.querySelectorAll('rect.chart-segment').length,
        activeSliceCount: node.querySelectorAll('.chart-hit[role="button"]').length,
        comparisonBadges: [
          ...node.querySelectorAll('[data-comparison], .comparison-badge, .delta-badge'),
        ].map((badge) => badge.textContent.trim()),
        addDimensionControls: [...node.querySelectorAll('button')]
          .filter((button) => /add breakdown|add dimension/i.test(button.textContent))
          .map((button) => button.textContent.trim()),
      })),
    );
    const entry = {
      id: chart.id,
      known: true,
      state: observed.length ? 'observed' : 'absent',
      observed: observed[0] ?? null,
      supportedDimensions: observed.length ? ['harness'] : [],
      helperProbe: 'not_run',
    };

    // The helper expects a populated chart and a user action that adds a
    // dimension. Only probe when the chart exists with actual segments.
    if (observed[0]?.segmentCount > 0) {
      const expectedValue = observed[0].populatedCopy ?? observed[0].heading;
      const route = {
        url: `${ENV.base}/analytics?t=${ENV.token}`,
        ready: '.analytics-metrics[data-analytics-ready]',
        charts: chart.selector,
        prepare: async (probePage) => pickFilter(probePage, 'Repo', 'harbor'),
        bindings: {
          [chart.id]: {
            selector: chart.selector,
            populated: '.panel-sub',
            expectedValue,
            badges: '[data-comparison], .comparison-badge, .delta-badge',
            dimensions: {
              [chart.dimension]: {
                add: async (_page, scope) => {
                  await scope.getByRole('button', { name: 'Add breakdown' }).click();
                },
                added: `[data-breakdown-dimension="${chart.dimension}"]`,
                dimension: 'h3',
                dimensionLabel: 'Harness',
                segment: '[data-segment]',
                segmentLabel: 'harness segment',
                segmentValue: '[data-segment-value]',
                expectedValue,
                detail: 'dialog.analytics-slice[open]',
                detailLabel: 'h2',
                filter: {
                  key: 'repo',
                  value: 'Repo: harbor',
                  before: {
                    key: '.facet-chip[data-facet="repo"]',
                    value: '.facet-chip[data-facet="repo"] .txt',
                    keyAttribute: 'data-facet',
                  },
                  after: {
                    key: '.facet-chip[data-facet="repo"]',
                    value: '.facet-chip[data-facet="repo"] .txt',
                    keyAttribute: 'data-facet',
                  },
                },
              },
            },
            comparisons: {},
          },
        },
      };
      const inventory = {
        analytics: {
          [chart.id]: { dimensions: ['harness'], comparisons: [] },
        },
      };
      try {
        entry.helperProbe = 'passed';
        await assertAnalyticsBreakdowns(page, { inventory, routes: { analytics: route } });
      } catch (error) {
        const message = String(error?.message ?? error);
        const missingAddControl =
          entry.observed.addDimensionControls.length === 0 && message.includes('Add breakdown');
        entry.helperProbe = missingAddControl ? 'unsupported' : 'runner-error';
        entry.helperObservation = message.slice(0, 500);
        if (!missingAddControl) {
          result.probeErrors ??= [];
          result.probeErrors.push({ chart: chart.id, message: message.slice(0, 500) });
        }
      }
    } else {
      entry.helperProbe = 'skipped-empty-or-absent-chart';
    }
    result.charts.push(entry);
  }

  // Record the current populated chart slice dialog separately from UI-29's
  // add-dimension contract.
  const slice = page.locator('.analytics-panel .chart-hit[role="button"]').first();
  result.existingDrillDown.slice = { state: 'absent' };
  if (await slice.count()) {
    await slice.click();
    const dialog = page.locator('dialog.analytics-slice[open]');
    if (await dialog.count()) {
      result.existingDrillDown.slice = await dialog.evaluate((node) => ({
        state: 'observed',
        title: node.getAttribute('aria-label'),
        populatedRows: node.querySelectorAll('.analytics-session').length,
        populatedText: node.innerText.trim().slice(0, 500),
      }));
      await page.click('dialog.analytics-slice button[aria-label="Close"]');
    }
  }

  // A repo breakdown is a supported dimension in the current product. Record
  // whether its populated drill-in carries the active filter into Sessions.
  await pickFilter(page, 'Repo', 'harbor');
  const repoRow = page.locator('.analytics-row[data-breakdown="repo"][data-key="harbor"]');
  result.existingDrillDown.repoBreakdown = {
    state: (await repoRow.count()) ? 'observed' : 'absent',
  };
  if (await repoRow.count()) {
    await repoRow.click();
    await page.waitForFunction(() => history.state?.v === 'sessions');
    await page.waitForSelector('[data-session-row="list"]');
    result.existingDrillDown.repoBreakdown = await page.evaluate(() => ({
      state: 'observed',
      url: location.pathname + location.search,
      filterChips: [...document.querySelectorAll('.facet-chip')]
        .filter((chip) => chip.getClientRects().length)
        .map((chip) => chip.textContent.trim()),
      sessionRows: [...document.querySelectorAll('[data-session-row="list"]')]
        .map((row) => row.dataset.id)
        .sort(),
    }));
  }
} catch (error) {
  result.runnerError = {
    message: String(error?.message ?? error).slice(0, 1000),
    stack: String(error?.stack ?? '')
      .split('\n')
      .slice(0, 8),
  };
} finally {
  await page?.context().close();
  await browser?.close();
}

fs.mkdirSync(path.dirname(reportPath), { recursive: true });
fs.writeFileSync(reportPath, JSON.stringify(result, null, 2) + '\n');
console.log(
  JSON.stringify({ report: path.relative(process.cwd(), reportPath), helperVersion, productSha }),
);
if (result.runnerError) process.exitCode = 1;
