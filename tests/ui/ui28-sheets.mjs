// Focused UI-28 contract checks against served assets, independent of the full viewer suites.
import assert from 'node:assert/strict';
import fs from 'node:fs/promises';
import path from 'node:path';
import { chromium, webkit } from 'playwright';
import {
  ENV,
  context,
  served,
  settled,
  fixtureRequest,
  waitForFixtureHome,
  waitForFixtureRead,
} from './lib.mjs';
import { launchOptions } from './launch-options.mjs';
import { assertModalBottomSheet } from './lib/bottom-sheet.mjs';

const output = path.join(ENV.out, 'ui28-sheets');
await fs.mkdir(output, { recursive: true });
const results = [];
const failures = [];

// Resolve only the selected session's native source; no transcript census or cost assertions.
async function sessionPath(key = 'harbor', base = ENV.base, token = ENV.token) {
  const request = await fixtureRequest(base, token);
  await waitForFixtureHome(request);
  const sources = await (await request('/api/session-sources')).json();
  for (const source of sources.items) {
    const query = new URLSearchParams({
      machine: source.source_key,
      scope: 'current',
      limit: '100',
    });
    const page = await waitForFixtureRead(
      request,
      '/api/sessions?' + query,
      (value) => value.completeness?.state === 'complete',
    );
    if (page.items.some((item) => item.key === key))
      return '/session/' + encodeURIComponent(source.source_key) + '/' + encodeURIComponent(key);
  }
  throw new Error('Sample session ' + key + ' is missing');
}

async function gallery(browser, viewport) {
  const ctx = await context(browser, { viewport });
  try {
    const page = await ctx.newPage();
    page.errors = [];
    page.on('pageerror', (error) => page.errors.push(error.message));
    page.setDefaultTimeout(10000);
    const response = await page.goto(ENV.base + '/shell.css?t=' + ENV.token);
    assert.ok(response.ok(), 'served shell stylesheet');
    // Reuse the real origin's CSP and assets, just as the shared shell gallery suite does.
    const headers = Object.fromEntries(
      Object.entries(response.headers()).filter(
        ([name]) =>
          ![
            'content-type',
            'content-length',
            'content-encoding',
            'etag',
            'set-cookie',
            'date',
            'connection',
            'transfer-encoding',
            'keep-alive',
          ].includes(name),
      ),
    );
    const body = await fs.readFile(new URL('./shell-gallery.html', import.meta.url), 'utf8');
    await page.route(ENV.base + '/__shell-gallery.html', (route) =>
      route.fulfill({ status: 200, contentType: 'text/html; charset=utf-8', headers, body }),
    );
    await page.goto(ENV.base + '/__shell-gallery.html');
    await page.locator('.sh-select[data-label="Room"] .sh-select-trigger').waitFor();
    await page.evaluate(() => document.fonts.ready);
    return page;
  } catch (error) {
    await ctx.close();
    throw error;
  }
}

async function surface(page, tag, options) {
  const record = { name: tag, pass: false };
  results.push(record);
  try {
    const result = await assertModalBottomSheet(page, {
      ...options,
      name: tag,
      open: async () => {
        await options.open();
        await page.locator(options.sheet).waitFor({ state: 'visible' });
        await page.screenshot({ path: path.join(output, tag + '-open.png') });
      },
    });
    record.metrics = result.metrics;
    assert.deepEqual(page.errors, [], tag + ': page errors');
    record.pass = true;
    console.log('PASS ' + tag);
  } catch (error) {
    record.error = error.stack;
    await page.screenshot({ path: path.join(output, tag + '-failure.png') }).catch(() => {});
    throw error;
  } finally {
    await fs.writeFile(path.join(output, 'report.json'), JSON.stringify(results, null, 2) + '\n');
  }
}

const selectedSession = await sessionPath();
for (const [engine, launcher] of Object.entries({ chromium, webkit })) {
  let browser;
  try {
    browser = await launcher.launch(engine === 'chromium' ? launchOptions() : {});
    for (const viewport of [
      { width: 360, height: 800 },
      { width: 390, height: 844 },
    ]) {
      const prefix = engine + '-' + viewport.width + 'x' + viewport.height;
      try {
        const shell = await gallery(browser, viewport);
        try {
          await surface(shell, prefix + '-shell', {
            sheet: 'dialog#details-sheet',
            open: () => shell.locator('[data-open="details-sheet"]').dispatchEvent('click'),
            close: () => shell.click('#details-sheet [data-close]'),
          });
          await surface(shell, prefix + '-select', {
            sheet: 'dialog.sh-select-sheet',
            scrollBody: '.sh-select-list',
            open: () =>
              shell
                .locator('.sh-select[data-label="Room"] .sh-select-trigger')
                .dispatchEvent('click'),
            close: () => shell.click('dialog.sh-select-sheet .sh-select-close'),
          });
        } finally {
          await shell.context().close();
        }

        const viewer = await served(browser, { viewport, timeout: 10000, path: selectedSession });
        try {
          await viewer.locator('[aria-label="Transcript"] [data-entry-key]').first().waitFor();
          await settled(viewer);
          await viewer.waitForFunction(async () => {
            const frame = () => new Promise((resolve) => requestAnimationFrame(resolve));
            const bottom = () => document.documentElement.scrollHeight - innerHeight;
            await frame();
            const first = scrollY;
            await frame();
            return scrollY === first && scrollY >= bottom() - 1;
          });
          await surface(viewer, prefix + '-session-menu', {
            sheet: 'dialog.panel.session-menu:not(.full)',
            scrollBody: '.panel-b',
            open: async () => {
              await viewer.waitForFunction(() => !history.state?.sheet);
              await viewer.locator('#more-btn').dispatchEvent('click');
            },
            close: () => viewer.click('dialog.session-menu .panel-h .ibtn'),
          });
          await viewer.waitForFunction(() => !history.state?.sheet);
          await viewer.goto(ENV.base + '/analytics');
          await settled(viewer);
          await viewer.locator('.analytics-panel .chart-hit[role=button]').first().waitFor();
          await surface(viewer, prefix + '-analytics-slice', {
            sheet: 'dialog.panel.analytics-slice:not(.full)',
            scrollBody: '.panel-b',
            open: async () => {
              await viewer.waitForFunction(() => !history.state?.sheet);
              await viewer
                .locator('.analytics-panel .chart-hit[role=button]')
                .first()
                .dispatchEvent('click');
            },
            close: () => viewer.click('dialog.analytics-slice button[aria-label="Close"]'),
          });
          await viewer.waitForFunction(() => !history.state?.sheet);
          await viewer.goto(ENV.base + '/sessions');
          await settled(viewer);
          const openFilters = async () => {
            await viewer.waitForFunction(() => !history.state?.sheet);
            await viewer.locator('.facet-filters .facet-btn').dispatchEvent('click');
          };
          await surface(viewer, prefix + '-filters', {
            sheet: 'dialog.filters-sheet',
            scrollBody: '.vb',
            open: openFilters,
            close: () => viewer.click('dialog.filters-sheet .fdone'),
          });
          await openFilters();
          await viewer.locator('dialog.filters-sheet[open]').waitFor();
          await surface(viewer, prefix + '-filters-nested-select', {
            sheet: 'dialog.sh-select-sheet',
            scrollBody: '.sh-select-list',
            backgroundScrollTarget: '.filters-sheet .vb',
            open: () =>
              viewer
                .locator('.filters-sheet .sh-select[data-label="Repo"] .sh-select-trigger')
                .dispatchEvent('click'),
            close: () => viewer.click('dialog.sh-select-sheet .sh-select-close'),
          });
          await viewer.waitForFunction(() => !history.state?.shSelect);
          assert.ok(
            await viewer.evaluate(
              () =>
                document.querySelector('dialog.filters-sheet')?.open &&
                document.documentElement.classList.contains('ui-sheet-open'),
            ),
            'nested Select dismissal must preserve the Filters scroll lock',
          );
          await viewer.click('.filters-sheet .fdone');
          await viewer.waitForFunction(
            () => !document.documentElement.classList.contains('ui-sheet-open'),
          );
        } finally {
          await viewer.context().close();
        }

        const kids = await served(browser, { viewport, timeout: 10000 });
        try {
          await kids.locator('#lanes .treeitem').first().waitFor({ state: 'attached' });
          await kids.getByRole('button', { name: 'Open menu', exact: true }).click();
          const root = kids.locator('#lanes > .treeitem').filter({
            has: kids.locator(':scope > .tree-row > .srow .nm', { hasText: /^atlas ingest$/ }),
          });
          assert.equal(await root.count(), 1);
          if ((await root.getAttribute('aria-expanded')) !== 'true')
            await root.locator(':scope > .tree-row .tree-toggle').click();
          const all = root.locator(':scope > .tree-group > .tree-all');
          await all.waitFor();
          await surface(kids, prefix + '-child-sessions', {
            sheet: 'dialog.kids-sheet',
            scrollBody: '.vb',
            backgroundScrollTarget: '#side-list',
            open: async () => {
              await kids.waitForFunction(() => !history.state?.sheet);
              await all.dispatchEvent('click');
            },
            close: () => kids.getByRole('button', { name: 'Close', exact: true }).click(),
          });
        } finally {
          await kids.context().close();
        }
      } catch (error) {
        const record = results.find((result) => result.name.startsWith(prefix) && !result.pass) ?? {
          name: prefix + '-setup',
          pass: false,
          error: error.stack,
        };
        if (!results.includes(record)) results.push(record);
        failures.push(record.name);
        console.error('FAIL ' + record.name + '\n' + error.stack);
        await fs.writeFile(
          path.join(output, 'report.json'),
          JSON.stringify(results, null, 2) + '\n',
        );
      }
    }
  } catch (error) {
    failures.push(engine + '-launch');
    results.push({ name: engine + '-launch', pass: false, error: error.stack });
    console.error('FAIL ' + engine + '-launch\n' + error.stack);
    await fs.writeFile(path.join(output, 'report.json'), JSON.stringify(results, null, 2) + '\n');
  } finally {
    await browser?.close();
  }
}
assert.deepEqual(failures, [], 'UI-28 failures across the browser/viewport matrix');
assert.equal(results.length, 28, 'six surfaces plus nested Select in all four configurations');
assert.ok(results.every((result) => result.pass));
