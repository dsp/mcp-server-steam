// Checks that need no browser: the files are self-contained, safe by construction, and in step with
// each other, with resources.json and with the README.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { readdir } from 'node:fs/promises';
import { manifest, readUi, UI_DIR } from './harness.mjs';
import { BLOCKS, SOURCE, block } from './sync-shared.mjs';

const views = await Promise.all(manifest.views.map(async (entry) => ({ ...entry, html: await readUi(entry.file) })));
const readme = await readUi('README.md');
const absent = (html, pattern, message) => assert.equal(pattern.test(html), false, `${message}: found ${pattern}`);
const scriptOf = (html) => html.slice(html.indexOf('<script>') + 8, html.lastIndexOf('</script>'));

test('shared blocks are byte-identical in every view that carries them', async () => {
  const source = await readUi(SOURCE);
  for (const [begin, end, copies] of BLOCKS) {
    const expected = block(source, begin, end);
    assert.ok(expected.length > 200, `${begin} is not empty`);
    for (const file of copies) {
      assert.equal(block(await readUi(file), begin, end), expected, `${file}: ${begin} differs from ${SOURCE}; run npm run sync`);
    }
  }
  // The bridge itself is in the block every view shares.
  const [begin, end, copies] = BLOCKS[1];
  assert.match(block(source, begin, end), /const bridge = /);
  assert.deepEqual([SOURCE, ...copies].sort(), manifest.views.map((entry) => entry.file).sort());
});

test('each view is one self-contained file', () => {
  for (const { file, html } of views) {
    assert.equal(html.match(/<script/g).length, 1, `${file}: one inline script`);
    assert.equal(html.match(/<style/g).length, 1, `${file}: one inline style`);
    absent(html, /<script[^>]+src=|<link\b|@import|<iframe|<object|<embed|<base\b|<form\b/i, file);
    absent(html, /\burl\(/, `${file}: no CSS url()`);
    absent(html, /\bfetch\(|XMLHttpRequest|WebSocket|EventSource|sendBeacon|importScripts|\bimport\(/, `${file}: no network APIs`);
    assert.ok(Buffer.byteLength(html) < 36 * 1024, `${file} is ${Buffer.byteLength(html)} bytes; keep views small`);
  }
});

test('no HTML-parsing sinks, eval, inline handlers or javascript: URLs', () => {
  const banned = [
    /innerHTML/, /outerHTML/, /insertAdjacentHTML/, /document\.write/, /DOMParser/, /createContextualFragment/, /srcdoc/,
    /\beval\s*\(/, /new Function/, /set(?:Timeout|Interval)\s*\(\s*['"`]/, /javascript:/i,
    /\son[a-z]+\s*=\s*["'][^"']/i, // an inline handler attribute in markup
    /\.on[a-z]+\s*=/, // an on* property assignment; the views use addEventListener only
  ];
  for (const { file, html } of views) {
    for (const pattern of banned) absent(html, pattern, file);
  }
});

test('no invisible or bidirectional control characters in the sources', () => {
  for (const { file, html } of views) {
    const odd = [...html].filter((ch) => /[\p{Cc}\p{Cf}]/u.test(ch) && ch !== '\n');
    assert.deepEqual(odd.map((ch) => ch.codePointAt(0).toString(16)), [], file);
  }
});

test('every view validates the message source and never posts to another window', () => {
  for (const { file, html } of views) {
    const script = scriptOf(html);
    assert.match(script, /event\.source !== window\.parent\) return/, file);
    assert.equal(script.match(/postMessage\(/g).length, 1, `${file}: one postMessage call site`);
    assert.match(script, /window\.parent\.postMessage\(/, file);
    assert.equal(script.match(/addEventListener\('message'/g).length, 1, file);
  }
});

test('resources.json describes the three views', () => {
  assert.equal(manifest.mimeType, 'text/html;profile=mcp-app');
  assert.deepEqual(manifest.views.map((entry) => [entry.uri, entry.tool]), [
    ['ui://steam/recommendations.html', 'recommend_games'],
    ['ui://steam/buy-advice.html', 'get_buy_advice'],
    ['ui://steam/memories.html', 'list_memories'],
  ]);
  for (const entry of manifest.views) {
    assert.equal(entry.uri, `ui://steam/${entry.file}`);
    assert.equal(typeof entry.meta.ui.prefersBorder, 'boolean');
    assert.deepEqual(Object.keys(entry.meta.ui.csp ?? {}).filter((key) => key !== 'resourceDomains'), [], 'only images are loaded');
  }
});

test('image allow-list, in-file CSP and resource metadata agree', () => {
  for (const { file, html, meta } of views) {
    const declared = meta.ui.csp?.resourceDomains ?? [];
    const hosts = /const IMAGE_HOSTS = \[([^\]]*)\]/.exec(html)?.[1].match(/[a-z0-9.-]+\.[a-z]+/g) ?? [];
    const policy = /http-equiv="Content-Security-Policy" content="([^"]+)"/.exec(html)[1];
    const directives = Object.fromEntries(policy.split(';').map((part) => part.trim().split(/\s+/)).map(([name, ...values]) => [name, values]));

    assert.deepEqual(hosts.map((host) => `https://${host}`), declared, `${file}: IMAGE_HOSTS matches resourceDomains`);
    assert.deepEqual(directives['img-src'] ?? [], declared, `${file}: CSP img-src matches resourceDomains`);
    assert.deepEqual(directives['default-src'], ["'none'"], file);
    assert.deepEqual(directives['script-src'], ["'unsafe-inline'"], file);
    assert.deepEqual(directives['style-src'], ["'unsafe-inline'"], file);
    assert.equal(directives['connect-src'], undefined, `${file}: connections fall back to default-src 'none'`);
    for (const origin of declared) {
      assert.match(origin, /^https:\/\/[a-z0-9-]+(\.[a-z0-9-]+)+$/, 'exact https origins, no wildcards');
      assert.match(origin, /steamstatic\.com$|steamcdn-a\.akamaihd\.net$|media\.steampowered\.com$/, `${origin} is a Steam CDN host`);
    }
  }
  assert.equal(views.find((view) => view.file === 'memories.html').meta.ui.csp, undefined, 'memories loads nothing');
});

test('link allow-list is the Steam store and community only', () => {
  for (const { file, html } of views.filter((view) => view.file !== 'memories.html')) {
    assert.match(html, /const LINK_HOSTS = \['store\.steampowered\.com', 'steamcommunity\.com'\];/, file);
  }
});

test('the tools each view calls are the ones resources.json lists', () => {
  for (const { file, html, calls } of views) {
    const called = [...new Set([...html.matchAll(/callTool\('([a-z_]+)'/g)].map((match) => match[1]))];
    assert.deepEqual(called.sort(), [...calls].sort(), file);
  }
});

test('README records the metadata the Rust side must serve', () => {
  assert.ok(readme.includes(manifest.mimeType));
  for (const entry of manifest.views) {
    assert.ok(readme.includes(`\`${entry.uri}\``), entry.uri);
    assert.ok(readme.includes(`\`${entry.tool}\``), entry.tool);
    for (const tool of entry.calls) assert.ok(readme.includes(`\`${tool}\``), tool);
    for (const origin of entry.meta.ui.csp?.resourceDomains ?? []) assert.ok(readme.includes(origin), `${origin} in README`);
  }
});

test('samples are valid JSON and nothing but the samples lives in samples/', async () => {
  const names = (await readdir(new URL('samples/', UI_DIR))).sort();
  assert.deepEqual(names, ['buy-advice-edge.json', 'buy-advice.json', 'memories-empty.json', 'memories.json',
    'recommendations-private.json', 'recommendations.json']);
  for (const name of names) JSON.parse(await readUi(`samples/${name}`));
});
