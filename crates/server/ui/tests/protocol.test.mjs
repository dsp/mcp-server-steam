// The view side of the MCP Apps protocol, exercised against the reference AppBridge host for all three views.
import assert from 'node:assert/strict';
import { after, before, describe, test } from 'node:test';
import { FULL_CAPABILITIES, imageOrigins, sample, startHarness, toolResult } from './harness.mjs';

const CASES = [
  { view: 'recommendations', data: 'recommendations', app: 'steam-recommendations', loading: 'Finding games for you', landmark: 'Hades II' },
  { view: 'buy-advice', data: 'buy-advice', app: 'steam-buy-advice', loading: 'Weighing it up', landmark: 'ELDEN RING' },
  { view: 'memories', data: 'memories', app: 'steam-memories', loading: 'Loading your memories', landmark: 'Avoids: Horror' },
];

let harness;
before(async () => { harness = await startHarness(); });
after(() => harness.close());

for (const { view, data, app, loading, landmark } of CASES) {
  describe(view, () => {
    test('handshake: ui/initialize, then initialized, then nothing until the result arrives', async () => {
      const v = await harness.openView({ view });
      const fromView = (await v.wire()).filter(([direction]) => direction === 'view->host').map(([, message]) => message);
      assert.deepEqual(fromView[0], {
        jsonrpc: '2.0', id: 1, method: 'ui/initialize',
        params: { appInfo: { name: app, version: '1.0.0' }, appCapabilities: {}, protocolVersion: '2026-01-26' },
      });
      assert.deepEqual(fromView[1], { jsonrpc: '2.0', method: 'ui/notifications/initialized' });
      assert.deepEqual(v.events[0], ['initialized', { name: app, version: '1.0.0' }]);
      await v.settle();
      const later = (await v.sent('ui/notifications/size-changed')).length;
      assert.equal((await v.wire()).filter(([direction]) => direction === 'view->host').length, 2 + later, 'only size reports follow');

      // Loading state while the tool runs.
      assert.equal(await v.frame.locator('#app').getAttribute('aria-busy'), 'true');
      assert.match(await v.frame.locator('#app').innerText(), new RegExp(loading));
      assert.deepEqual(v.consoleErrors, []);
    });

    test('renders structuredContent and reports its size', async () => {
      const v = await harness.openView({ view, structured: await sample(data) });
      assert.match(await v.frame.locator('#app').innerText(), new RegExp(landmark));
      await v.settle(300);
      const sizes = (await v.sent('ui/notifications/size-changed')).map((message) => message.params);
      const last = sizes.at(-1);
      const content = await v.frame.evaluate(() => Math.ceil(document.documentElement.getBoundingClientRect().height));
      assert.equal(last.height, content, 'reported height is the content height');
      assert.equal(last.width, await v.frame.evaluate(() => window.innerWidth));
      assert.ok(last.height > 200);
      // The host fitted the iframe, so the view does not scroll in either direction.
      assert.equal(await v.page.evaluate(() => window.viewFrame.clientHeight), last.height);
      assert.ok(await v.fitsWidth());
      // Debounced: far fewer reports than layout changes, and never two identical ones in a row.
      assert.ok(sizes.length <= 4, `${sizes.length} size reports`);
      sizes.forEach((size, i) => i && assert.notDeepEqual(size, sizes[i - 1]));
      assert.deepEqual(v.consoleErrors, []);
    });

    test('reports a new size when the content reflows', async () => {
      const v = await harness.openView({ view, structured: await sample(data), width: 900 });
      await v.settle(300);
      const before = (await v.sent('ui/notifications/size-changed')).at(-1).params;
      await v.page.setViewportSize({ width: 420, height: 700 });
      await v.settle(400);
      const afterResize = (await v.sent('ui/notifications/size-changed')).at(-1).params;
      assert.ok(afterResize.width < before.width);
      assert.ok(afterResize.height > before.height, 'narrower means taller');
    });

    test('falls back to the text content without structuredContent', async () => {
      const v = await harness.openView({ view, result: { content: [{ type: 'text', text: 'First block.' }, { type: 'text', text: '<b>Second</b> block.' }] } });
      assert.equal(await v.frame.locator('pre.fallback').innerText(), 'First block.\n\n<b>Second</b> block.');
      assert.equal(await v.frame.locator('pre.fallback b').count(), 0, 'text stays text');
    });

    test('falls back to the text content when the structured content has another shape', async () => {
      const v = await harness.openView({ view, structured: { unexpected: true, items: 'x', advice: 1, memories: {} }, text: 'Readable summary.' });
      assert.equal(await v.frame.locator('pre.fallback').innerText(), 'Readable summary.');
      assert.deepEqual(v.consoleErrors, []);
    });

    test('says so when the result has nothing to show', async () => {
      const v = await harness.openView({ view, result: { content: [] } });
      assert.match(await v.frame.locator('#app').innerText(), /Nothing to show/);
    });

    test('shows a tool error as an error', async () => {
      const v = await harness.openView({ view, result: { isError: true, content: [{ type: 'text', text: 'Your Steam library is private.' }] } });
      const alert = v.frame.getByRole('alert');
      assert.match(await alert.innerText(), /could not be loaded/);
      assert.match(await alert.innerText(), /Your Steam library is private\./);
    });

    test('shows a cancelled tool call', async () => {
      const v = await harness.openView({ view });
      await v.page.evaluate(() => window.bridge.sendToolCancelled({ reason: 'Stopped by the user' }));
      await v.frame.getByText('Cancelled').waitFor();
      assert.match(await v.frame.locator('#app').innerText(), /Stopped by the user/);
      assert.equal(await v.frame.locator('#app').getAttribute('aria-busy'), 'false');
    });

    test('follows the host theme and style variables, initially and on change', async () => {
      const v = await harness.openView({
        view, structured: await sample(data),
        hostContext: { theme: 'dark', styles: { variables: { '--color-background-primary': 'rgb(1, 2, 3)', '--color-text-primary': 'rgb(250, 251, 252)', '--font-sans': 'Georgia, serif' } } },
      });
      const look = () => v.frame.evaluate(() => {
        const style = getComputedStyle(document.body);
        return { theme: document.documentElement.dataset.theme, scheme: getComputedStyle(document.documentElement).colorScheme, bg: style.backgroundColor, fg: style.color, font: style.fontFamily };
      });
      assert.deepEqual(await look(), { theme: 'dark', scheme: 'dark', bg: 'rgb(1, 2, 3)', fg: 'rgb(250, 251, 252)', font: 'Georgia, serif' });

      await v.setHostContext({ theme: 'light', styles: { variables: { '--color-background-primary': 'rgb(254, 253, 252)', '--color-text-primary': 'rgb(9, 8, 7)' } } });
      await v.settle();
      assert.equal((await v.wire()).some(([direction, message]) => direction === 'host->view' && message.method === 'ui/notifications/host-context-changed'), true);
      const changed = await look();
      assert.deepEqual([changed.theme, changed.scheme, changed.bg, changed.fg], ['light', 'light', 'rgb(254, 253, 252)', 'rgb(9, 8, 7)']);
    });

    test('light and dark fallbacks follow prefers-color-scheme when the host sends no theme', async () => {
      const luminance = (rgb) => { // WCAG relative luminance
        const [r, g, b] = rgb.match(/\d+/g).map((channel) => channel / 255).map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
        return 0.2126 * r + 0.7152 * g + 0.0722 * b;
      };
      for (const colorScheme of ['light', 'dark']) {
        const v = await harness.openView({ view, structured: await sample(data), colorScheme });
        const { bg, fg, family } = await v.frame.evaluate(() => {
          const style = getComputedStyle(document.body);
          return { bg: style.backgroundColor, fg: style.color, family: style.fontFamily };
        });
        const contrast = (Math.max(luminance(bg), luminance(fg)) + 0.05) / (Math.min(luminance(bg), luminance(fg)) + 0.05);
        assert.equal(luminance(bg) < 0.5, colorScheme === 'dark', `${colorScheme}: background ${bg}`);
        assert.ok(contrast > 7, `${colorScheme}: text contrast ${contrast.toFixed(1)}`);
        assert.match(family, /^system-ui/);
        await v.close();
      }
    });

    test('applies safe area insets from the host context', async () => {
      const v = await harness.openView({ view, structured: await sample(data) });
      const padding = () => v.frame.evaluate(() => parseFloat(getComputedStyle(document.body).paddingTop));
      const base = await padding();
      await v.setHostContext({ safeAreaInsets: { top: 20, right: 0, bottom: 0, left: 0 } });
      await v.settle();
      assert.equal(await padding(), base + 20);
    });

    test('answers ui/resource-teardown and goes quiet afterwards', async () => {
      const v = await harness.openView({ view, structured: await sample(data) });
      await v.settle(300);
      assert.deepEqual(await v.page.evaluate(() => window.bridge.teardownResource({})), {});
      const count = (await v.wire()).filter(([direction]) => direction === 'view->host').length;
      await v.page.setViewportSize({ width: 400, height: 700 });
      await v.settle(400);
      assert.equal((await v.wire()).filter(([direction]) => direction === 'view->host').length, count, 'no messages after teardown');
    });

    test('answers ping and rejects unknown host requests', async () => {
      const v = await harness.openView({ view, structured: await sample(data) });
      const replies = await v.page.evaluate(() => new Promise((resolve) => {
        const seen = [];
        window.addEventListener('message', (event) => {
          if (event.data && (event.data.id === 9001 || event.data.id === 9002)) seen.push(event.data);
          if (seen.length === 2) resolve(seen);
        });
        window.viewFrame.contentWindow.postMessage({ jsonrpc: '2.0', id: 9001, method: 'ping' }, '*');
        window.viewFrame.contentWindow.postMessage({ jsonrpc: '2.0', id: 9002, method: 'ui/made-up', params: {} }, '*');
      }));
      assert.deepEqual(replies, [
        { jsonrpc: '2.0', id: 9001, result: {} },
        { jsonrpc: '2.0', id: 9002, error: { code: -32601, message: 'Method not found' } },
      ]);
    });

    test('ignores messages that do not come from the host frame, and malformed ones that do', async () => {
      const v = await harness.openView({ view, structured: await sample(data) });
      const shown = await v.frame.locator('#app').innerText();
      // From the view's own window: event.source is not window.parent.
      await v.frame.evaluate(() => window.postMessage({
        jsonrpc: '2.0', method: 'ui/notifications/tool-result', params: { content: [{ type: 'text', text: 'SPOOFED' }] },
      }, '*'));
      // From the host, but not JSON-RPC 2.0, or with junk params.
      await v.page.evaluate(() => {
        const target = window.viewFrame.contentWindow;
        for (const junk of [null, 'tool-result', 42, { method: 'ui/notifications/tool-result' }, { jsonrpc: '1.0', method: 'ui/notifications/tool-result', params: {} },
          { jsonrpc: '2.0', method: 'ui/notifications/host-context-changed', params: 'dark' }, { jsonrpc: '2.0', id: 777, result: {} }]) target.postMessage(junk, '*');
      });
      await v.settle();
      assert.equal(await v.frame.locator('#app').innerText(), shown);
      assert.deepEqual(v.consoleErrors, []);
    });

    test('loads nothing but artwork from the declared image origins', async () => {
      const v = await harness.openView({ view, structured: await sample(data) });
      await v.settle(300);
      const external = v.external();
      const allowed = imageOrigins(view);
      for (const url of external) assert.ok(allowed.includes(new URL(url).origin), `unexpected request ${url}`);
      assert.equal(external.length > 0, view !== 'memories', 'artwork is requested where the view shows games');
      assert.deepEqual(v.consoleErrors, [], 'no CSP violations');
    });

    test('works at 320 px without horizontal scrolling', async () => {
      const v = await harness.openView({ view, structured: await sample(data), width: 320 + 32 });
      assert.equal(await v.frame.evaluate(() => window.innerWidth), 320);
      assert.ok(await v.fitsWidth());
      const overflowing = await v.frame.evaluate(() => [...document.querySelectorAll('#app *')]
        .filter((node) => node.getBoundingClientRect().right > window.innerWidth + 0.5 && !node.closest('.sr')).length);
      assert.equal(overflowing, 0, 'no element sticks out on the right');
    });
  });
}

test('opened without a host, a view explains itself instead of staying blank', async () => {
  const page = await harness.openStandalone('memories');
  await page.getByText('This view could not connect').waitFor();
  assert.match(await page.locator('#app').innerText(), /Open this view from an app that supports MCP Apps/);
});

test('a host that never answers ui/initialize leaves an error, not a spinner', async () => {
  // A bare iframe on a page that ignores postMessage.
  const page = await harness.openStandalone('memories');
  await page.clock.install();
  await page.setContent('<iframe sandbox="allow-scripts" style="width:600px;height:300px"></iframe>');
  const html = await (await fetch(`${harness.base}/views/buy-advice.html`)).text();
  await page.locator('iframe').evaluate((iframe, source) => { iframe.srcdoc = source; }, html);
  const frame = page.frames().find((candidate) => candidate !== page.mainFrame());
  await frame.getByText('Weighing it up').waitFor();
  await page.clock.fastForward(11_000);
  await frame.getByText('This view could not connect').waitFor();
  assert.match(await frame.locator('#app').innerText(), /did not answer in time/);
});

test('a request the host never answers times out and leaves the action usable', async () => {
  const v = await harness.openView({
    view: 'recommendations', structured: await sample('recommendations'), fakeClock: true,
    tools: { save_memory: () => new Promise(() => {}) },
  });
  const card = v.frame.locator('.card').first();
  await card.getByRole('button', { name: 'Not interested in Hades II' }).click();
  await v.page.clock.fastForward(29_000);
  assert.equal(await card.locator('.msg').innerText(), '');
  await v.page.clock.fastForward(2_000);
  await card.getByText('The app did not answer in time.').waitFor();
  const button = card.getByRole('button', { name: 'Not interested in Hades II' });
  assert.equal(await button.isVisible(), true, 'a timeout is not a refusal');
  assert.equal(await button.isEnabled(), true);
});

test('capabilities the host does not declare are never used', async () => {
  for (const { view, data } of CASES) {
    const v = await harness.openView({ view, structured: await sample(data), capabilities: {} });
    await v.settle();
    assert.equal(await v.frame.locator('[data-needs]:visible').count(), 0, `${view}: no gated control is visible`);
    const requests = (await v.wire()).filter(([direction, message]) => direction === 'view->host' && 'id' in message).map(([, message]) => message.method);
    assert.deepEqual(requests, ['ui/initialize'], view);
    await v.close();
  }
  assert.ok(Object.keys(FULL_CAPABILITIES).length > 0);
});

test('a tool result is taken from structuredContent even when the text differs', async () => {
  const v = await harness.openView({ view: 'memories', result: toolResult({ memories: [] }, 'You have no memories.') });
  assert.match(await v.frame.locator('#app').innerText(), /Nothing saved yet/);
  assert.equal(await v.frame.getByText('You have no memories.').count(), 0);
});
