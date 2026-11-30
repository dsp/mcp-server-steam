// Shared test harness: serves the views, bundles the AppBridge test host, drives headless Chromium.
import { createServer } from 'node:http';
import { readFile } from 'node:fs/promises';
import { build } from 'esbuild';
import { chromium } from 'playwright';

export const UI_DIR = new URL('../', import.meta.url);
export const readUi = (path) => readFile(new URL(path, UI_DIR), 'utf8');
export const manifest = JSON.parse(await readUi('resources.json'));
export const sample = async (name) => JSON.parse(await readUi(`samples/${name}.json`));
export const VIEWS = manifest.views.map((view) => view.file.replace('.html', ''));

/** Everything a full-featured host offers. Tests remove entries to model weaker hosts. */
export const FULL_CAPABILITIES = {
  openLinks: {},
  serverTools: {},
  logging: {},
  message: { text: {} },
  updateModelContext: { text: {}, structuredContent: {} },
};

const viewEntry = (view) => manifest.views.find((entry) => entry.file === `${view}.html`);

/** The image origins a view may load from, straight from its resource metadata. */
export const imageOrigins = (view) => viewEntry(view).meta.ui.csp?.resourceDomains ?? [];

/**
 * The strict policy a host derives from the resource metadata: inline script and style only,
 * images only from the declared resource domains, no connections, frames, forms or plugins.
 */
export function cspFor(view) {
  const images = imageOrigins(view).join(' ') || "'none'";
  return [
    "default-src 'none'", "script-src 'unsafe-inline'", "style-src 'unsafe-inline'", `img-src ${images}`,
    "connect-src 'none'", "frame-src 'none'", "object-src 'none'", "base-uri 'none'", "form-action 'none'",
  ].join('; ');
}

/** Where a view reads the tool prefix from, as the files have it: empty. */
export const PREFIX_SLOT = '<meta name="mcp-tool-prefix" content="">';

/** A view as the server serves it when its tools carry `prefix` (TOOL_PREFIX): the slot filled in. */
export const withToolPrefix = (html, prefix) => (prefix
  ? html.replace(PREFIX_SLOT, () => `<meta name="mcp-tool-prefix" content="${prefix}">`)
  : html);

/** Stand-in artwork so screenshots do not depend on reaching Steam's CDN. */
function fakeArtwork(url) {
  let hash = 0;
  for (const ch of url) hash = (hash * 31 + ch.charCodeAt(0)) >>> 0;
  const hue = hash % 360;
  return `<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 460 215">
    <defs><linearGradient id="g" x1="0" y1="0" x2="1" y2="1">
      <stop offset="0" stop-color="hsl(${hue} 45% 32%)"/><stop offset="1" stop-color="hsl(${(hue + 50) % 360} 55% 16%)"/>
    </linearGradient></defs>
    <rect width="460" height="215" fill="url(#g)"/>
    <circle cx="${90 + (hash % 280)}" cy="70" r="120" fill="hsl(${(hue + 20) % 360} 70% 60%)" opacity=".18"/>
    <circle cx="${380 - (hash % 200)}" cy="190" r="90" fill="hsl(${(hue + 300) % 360} 70% 70%)" opacity=".14"/>
  </svg>`;
}

export async function startHarness() {
  const bundle = await build({
    entryPoints: [new URL('host/host.js', import.meta.url).pathname],
    bundle: true, format: 'esm', platform: 'browser', write: false, logLevel: 'error',
  });
  const hostJs = bundle.outputFiles[0].text;

  const server = createServer(async (req, res) => {
    const path = new URL(req.url, 'http://localhost').pathname;
    try {
      if (path === '/host.html') {
        const background = new URL(req.url, 'http://localhost').searchParams.get('bg') || '#fff';
        res.setHeader('content-type', 'text/html');
        res.end(`<!doctype html><html><head><meta charset="utf-8"><title>test host</title>
          <style>html,body{margin:0;background:${background.replace(/[^#\w]/g, '')}}body{padding:16px}</style></head>
          <body><script type="module" src="/host.js"></script></body></html>`);
      } else if (path === '/host.js') {
        res.setHeader('content-type', 'text/javascript');
        res.end(hostJs);
      } else if (/^\/views\/[\w-]+\.html$/.test(path)) {
        const prefix = new URL(req.url, 'http://localhost').searchParams.get('prefix') || '';
        res.setHeader('content-type', 'text/html');
        res.end(withToolPrefix(await readUi(path.slice('/views/'.length)), prefix));
      } else {
        res.statusCode = 404;
        res.end('not found');
      }
    } catch (error) {
      res.statusCode = 500;
      res.end(String(error));
    }
  }).listen(0, '127.0.0.1');
  await new Promise((resolve) => server.once('listening', resolve));
  const base = `http://127.0.0.1:${server.address().port}`;
  const browser = await chromium.launch();
  const open = [];

  /**
   * Opens one view in the test host.
   *
   * - `structured` / `text` / `result`: the tool result to deliver (omit all three to leave the view loading)
   * - `tools`: { name: (args) => CallToolResult } answers proxied tools/call; throw to make the host refuse
   * - `on`: { 'ui/message' | 'ui/open-link' | 'ui/update-model-context': (params) => result } overrides
   * - `now`: pins the page's clock, for views that compare against the current time
   * - `toolPrefix`: serves the view as a server with this TOOL_PREFIX does
   */
  async function openView({
    view, structured, text = 'Plain text rendering of the result.', result, input = {}, tools = {}, on = {},
    capabilities = FULL_CAPABILITIES, hostContext = {}, width = 760, height = 700, colorScheme = 'light',
    locale = 'en-US', scale = 1, fakeClock = false, now, toolPrefix = '',
  }) {
    const context = await browser.newContext({
      viewport: { width, height }, colorScheme, locale, timezoneId: 'UTC', deviceScaleFactor: scale,
    });
    open.push(context);
    const page = await context.newPage();
    if (fakeClock) await page.clock.install(); // timers only move with page.clock.fastForward
    if (now) await page.clock.setFixedTime(new Date(now)); // Date.now() is pinned, timers run normally

    const requests = []; // every URL the browser tried to load, host page included
    const consoleErrors = [];
    const dialogs = [];
    await context.route('**/*', (route) => {
      const url = route.request().url();
      requests.push(url);
      if (url.startsWith(base)) return route.continue();
      if (imageOrigins(view).includes(new URL(url).origin)) {
        return route.fulfill({ contentType: 'image/svg+xml', body: fakeArtwork(url) });
      }
      return route.abort();
    });
    page.on('console', (message) => { if (message.type() === 'error') consoleErrors.push(message.text()); });
    page.on('pageerror', (error) => consoleErrors.push(`pageerror: ${error.message}`));
    page.on('dialog', (dialog) => { dialogs.push(dialog.message()); dialog.dismiss(); });

    const events = []; // [kind, params] for everything the view asked of the host
    let initialized;
    const ready = new Promise((resolve) => { initialized = resolve; });
    await page.exposeFunction('__hostCall', async (kind, params) => {
      events.push([kind, params]);
      try {
        if (kind === 'initialized') { initialized(); return {}; }
        if (kind === 'size-changed') return {};
        if (kind === 'tools/call') {
          const tool = tools[params.name];
          if (!tool) throw new Error(`Tool ${params.name} not found`);
          return { result: await tool(params.arguments) };
        }
        return { result: (await on[kind]?.(params)) ?? {} };
      } catch (error) {
        return { error: error.message };
      }
    });

    const background = colorScheme === 'dark' ? '#17191e' : '#fff';
    await page.goto(`${base}/host.html?bg=${encodeURIComponent(background)}`);
    await page.evaluate((config) => window.startHost(config), {
      viewUrl: `/views/${view}.html?prefix=${encodeURIComponent(toolPrefix)}`, csp: cspFor(view), capabilities, hostContext,
    });
    await Promise.race([ready, new Promise((_, reject) => {
      setTimeout(() => reject(new Error(`${view}: no ui/notifications/initialized within 10 s; console: ${consoleErrors.join(' | ')}`)), 10_000).unref();
    })]);
    const frame = page.frames().find((candidate) => candidate !== page.mainFrame());

    const handle = {
      page, frame, events, requests, consoleErrors, dialogs,
      /** Requests the view made that were not for the test host itself. */
      external: () => requests.filter((url) => !url.startsWith(base)),
      wire: () => page.evaluate(() => window.__wire),
      /** Messages the view sent with this method, oldest first. */
      async sent(method) {
        return (await handle.wire()).filter(([direction, message]) => direction === 'view->host' && message.method === method)
          .map(([, message]) => message);
      },
      /** Params of every request of this kind the host handled. */
      calls: (kind) => events.filter(([eventKind]) => eventKind === kind).map(([, params]) => params),
      sendInput: (args) => page.evaluate((params) => window.bridge.sendToolInput(params), { arguments: args }),
      async sendResult(toolResult) {
        await page.evaluate((params) => window.bridge.sendToolResult(params), toolResult);
        await frame.waitForFunction(() => document.getElementById('app').getAttribute('aria-busy') === 'false');
      },
      setHostContext: (ctx) => page.evaluate((params) => window.bridge.setHostContext(params), ctx),
      /** Lets debounced work (size reports, context updates) settle. */
      settle: (ms = 150) => page.waitForTimeout(ms),
      /** True when the view fits its width: nothing scrolls sideways. */
      fitsWidth: () => frame.evaluate(() => document.documentElement.scrollWidth <= window.innerWidth),
      close: () => context.close(),
    };

    await handle.sendInput(input);
    if (result || structured !== undefined) {
      await handle.sendResult(result ?? { content: [{ type: 'text', text }], structuredContent: structured });
    }
    return handle;
  }

  /** Opens a view as a top-level page, with no host around it. */
  async function openStandalone(view) {
    const context = await browser.newContext();
    open.push(context);
    const page = await context.newPage();
    await page.goto(`${base}/views/${view}.html`);
    return page;
  }

  async function close() {
    await Promise.all(open.map((context) => context.close().catch(() => {})));
    await browser.close();
    await new Promise((resolve) => server.close(resolve));
  }

  return { openView, openStandalone, close, base };
}

/** A successful tool result carrying structured content. */
export const toolResult = (structuredContent, text = 'ok') => ({ content: [{ type: 'text', text }], structuredContent });
