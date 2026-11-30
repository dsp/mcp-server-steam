// Streamable HTTP with `--auth none` (loopback) and `--auth token`: the
// official TypeScript client against `mcp-server-steam http`.
import assert from 'node:assert/strict';
import { SdkHttpError, UnauthorizedError } from '@modelcontextprotocol/client';
import { MODERN, rpc } from './lib/clients.mjs';
import { scenario } from './lib/scenario.mjs';
import { runToExit, STEAM_ID } from './lib/server.mjs';
import { callOk, smoke, TOOL_NAMES } from './lib/smoke.mjs';

const TOKEN = 'interop-token-0123456789abcdef0123456789abcdef';
const OTHER_TOKEN = 'interop-other-0123456789abcdef0123456789abcdef';
const WRONG_TOKEN = 'interop-wrong-0123456789abcdef0123456789abcdef';
const BROWSER_ORIGIN = 'https://app.example';

// ---------------------------------------------------------------------------
// --auth none
// ---------------------------------------------------------------------------

scenario('http none: the smoke subset on loopback', { steam: true }, async (world) => {
  const server = await world.http({ auth: 'none' });
  const { client } = await world.connect(server.url);

  assert.equal(client.getProtocolEra(), 'modern');
  assert.equal(client.getNegotiatedProtocolVersion(), MODERN);
  assert.equal(client.getServerVersion().name, 'mcp-server-steam');
  await smoke(client);

  // Stateless: one POST per request, and the log has a line for each.
  assert.match(server.log(), /MCP request method="tools\/call" tool="get_profile" status=200/);
});

scenario('http none: progress arrives on the stream of the call, and an abandoned call is dropped', { steam: true }, async (world) => {
  const steam = await world.steam();
  const server = await world.http({ auth: 'none' });
  const { client } = await world.connect(server.url);
  const { tools } = await client.listTools();

  // Progress: the answer to this POST becomes an event stream.
  const held = steam.hold('/IStoreBrowseService/GetItems');
  const progress = [];
  let firstUpdate;
  const sawProgress = new Promise((resolve) => { firstUpdate = resolve; });
  const pending = callOk(client, tools, 'get_taste_profile', { depth: 'full' }, {
    onprogress: (update) => { progress.push(update); firstUpdate(); },
  });
  await held.arrived;
  await sawProgress;
  held.release();
  const profile = await pending;
  assert.ok(progress.length >= 1);
  assert.ok(progress[0].message.length > 0);
  assert.equal(profile.structured.coverage.complete, true);

  // Cancellation: over HTTP the client hangs up, and the server stops working for it.
  const stuck = steam.hold('/IPlayerService/GetRecentlyPlayedGames');
  const abort = new AbortController();
  const outcome = client.callTool({ name: 'get_recent_activity', arguments: {} }, { signal: abort.signal })
    .then(() => 'answered', (error) => error);
  await stuck.arrived;
  abort.abort();
  assert.notEqual(await outcome, 'answered');
  await stuck.dropped;
  stuck.release();
  assert.equal((await callOk(client, tools, 'get_recent_activity')).structured.games.length, 1);
});

scenario('http none: the server only starts where nobody else can reach it', async () => {
  const env = { STEAM_ID };
  for (const [args, reason] of [
    [['http', '--listen', '0.0.0.0:0'], /refusing to serve without authentication on 0\.0\.0\.0/],
    [['http', '--listen', '127.0.0.1:0', '--public-url', 'https://steam.example.com'], /without authentication/],
  ]) {
    const refused = runToExit(args, env);
    assert.equal(refused.status, 2, `${args.join(' ')}: ${refused.stderr}`);
    assert.match(refused.stderr, reason);
    assert.match(refused.stderr, /--auth token|--auth oauth/, 'the refusal says what to do');
    assert.equal(refused.stdout, '');
  }
});

scenario('http none: the endpoint is POST /mcp, and /healthz says the server is up', async (world) => {
  const server = await world.http({ auth: 'none', fake: false });

  const health = await fetch(`${server.origin}/healthz`);
  assert.equal(health.status, 200);
  assert.deepEqual(await health.json(), { status: 'ok' });

  const get = await fetch(server.url);
  assert.equal(get.status, 405, 'no GET stream: the server is stateless');
  assert.equal(get.headers.get('allow'), 'POST');

  // The requests the SDK sends carry no session, and the answers set none.
  const listed = await rpc(server.url, 'tools/list');
  assert.equal(listed.status, 200);
  assert.equal(listed.headers.get('mcp-session-id'), null);
  assert.equal(listed.message.result.resultType, 'complete');
  assert.deepEqual(listed.message.result.tools.map((tool) => tool.name), TOOL_NAMES);
  assert.equal(listed.message.result.cacheScope, 'public');

  // A page of another site cannot use a server on this machine: a foreign Origin is refused.
  const rebound = await rpc(server.url, 'tools/list', {}, { headers: { origin: 'http://attacker.example' } });
  assert.equal(rebound.status, 403);
});

// ---------------------------------------------------------------------------
// --auth token
// ---------------------------------------------------------------------------

scenario('http token: the smoke subset with a bearer token', { steam: true }, async (world) => {
  const server = await world.http({ auth: 'token', tokens: [TOKEN, OTHER_TOKEN] });
  const { client } = await world.connect(server.url, { token: TOKEN });
  await smoke(client);

  // Every configured token acts as the configured account.
  const other = await world.connect(server.url, { token: OTHER_TOKEN });
  const { tools } = await other.client.listTools();
  assert.equal((await callOk(other.client, tools, 'get_profile')).structured.player.steam_id, STEAM_ID);

  assert.ok(!server.log().includes(TOKEN), 'tokens are not logged');
});

scenario('http token: no token and a wrong token are answered with 401', async (world) => {
  const server = await world.http({ auth: 'token', tokens: [TOKEN], fake: false });

  // As the SDK reports it.
  await assert.rejects(world.connect(server.url), (error) => {
    assert.ok(error instanceof SdkHttpError, `${error.constructor.name}: ${error.message}`);
    assert.equal(error.status, 401);
    return true;
  });
  await assert.rejects(world.connect(server.url, { token: WRONG_TOKEN }), (error) => {
    assert.ok(error instanceof UnauthorizedError || error.status === 401, `${error.constructor.name}: ${error.message}`);
    return true;
  });

  // On the wire: a Bearer challenge, nothing of the MCP surface, and no hint
  // about what a valid token looks like.
  const missing = await rpc(server.url, 'tools/list');
  assert.equal(missing.status, 401);
  assert.equal(missing.headers.get('www-authenticate'), 'Bearer realm="mcp-server-steam"');
  assert.equal(missing.message, undefined, 'not a JSON-RPC answer');
  assert.ok(!missing.text.includes('get_profile'));

  const wrong = await rpc(server.url, 'tools/list', {}, { token: WRONG_TOKEN });
  assert.equal(wrong.status, 401);
  assert.equal(wrong.headers.get('www-authenticate'), 'Bearer realm="mcp-server-steam", error="invalid_token"');

  // Not a bearer token at all, and a token in the URL: the same.
  const basic = await rpc(server.url, 'tools/list', {}, { headers: { authorization: `Basic ${btoa(`user:${TOKEN}`)}` } });
  assert.equal(basic.status, 401);
  const inQuery = await rpc(`${server.url}?access_token=${TOKEN}`, 'tools/list');
  assert.equal(inQuery.status, 401, 'a token is only accepted from the Authorization header');

  // The right one works on the same server.
  const right = await rpc(server.url, 'tools/list', {}, { token: TOKEN });
  assert.equal(right.status, 200);
  assert.equal(right.message.result.tools.length, TOOL_NAMES.length);

  // /healthz needs no token and says nothing but "ok".
  assert.equal((await fetch(`${server.origin}/healthz`)).status, 200);

  assert.ok(!server.log().includes(WRONG_TOKEN), 'a refused token is not logged either');
});

scenario('http token: without tokens the server does not start', async () => {
  const missing = runToExit(['http', '--auth', 'token'], { STEAM_ID });
  assert.equal(missing.status, 2);
  assert.match(missing.stderr, /MCP_AUTH_TOKENS/);
  const short = runToExit(['http', '--auth', 'token'], { STEAM_ID, MCP_AUTH_TOKENS: 'too-short' });
  assert.equal(short.status, 2);
  assert.match(short.stderr, /32 characters/);
  assert.ok(!short.stderr.includes('too-short'), 'a rejected token is not echoed');
});

// ---------------------------------------------------------------------------
// CORS, in both modes
// ---------------------------------------------------------------------------

for (const auth of ['none', 'token']) {
  scenario(`http ${auth}: a browser on an allowed origin gets through the preflight, any other origin is refused`, async (world) => {
    const server = await world.http({
      auth,
      fake: false,
      args: ['--allowed-origin', BROWSER_ORIGIN],
      ...(auth === 'token' && { tokens: [TOKEN] }),
    });
    const token = auth === 'token' ? TOKEN : undefined;

    // The preflight a browser sends for the SDK's request: no credentials, and it needs none.
    const preflight = await fetch(server.url, {
      method: 'OPTIONS',
      headers: {
        origin: BROWSER_ORIGIN,
        'access-control-request-method': 'POST',
        'access-control-request-headers': 'authorization, content-type, mcp-protocol-version, mcp-method, mcp-name',
      },
    });
    assert.equal(preflight.status, 204);
    assert.equal(preflight.headers.get('access-control-allow-origin'), BROWSER_ORIGIN, 'the origin itself, never a wildcard');
    assert.equal(preflight.headers.get('vary'), 'origin');
    assert.equal(preflight.headers.get('access-control-allow-methods'), 'POST, OPTIONS');
    const allowedHeaders = preflight.headers.get('access-control-allow-headers').split(',').map((name) => name.trim());
    for (const needed of ['content-type', 'authorization', 'accept', 'mcp-protocol-version', 'mcp-method', 'mcp-name']) {
      assert.ok(allowedHeaders.includes(needed), `${needed} is allowed: ${allowedHeaders}`);
    }
    assert.ok(Number(preflight.headers.get('access-control-max-age')) > 0);
    assert.equal(preflight.headers.get('access-control-allow-credentials'), null, 'cookies play no part');

    // The request that follows is readable from that origin, also when it is refused.
    const listed = await rpc(server.url, 'tools/list', {}, { token, headers: { origin: BROWSER_ORIGIN } });
    assert.equal(listed.status, 200);
    assert.equal(listed.headers.get('access-control-allow-origin'), BROWSER_ORIGIN);
    assert.match(listed.headers.get('vary'), /origin/);
    if (auth === 'token') {
      const refused = await rpc(server.url, 'tools/list', {}, { headers: { origin: BROWSER_ORIGIN } });
      assert.equal(refused.status, 401);
      assert.equal(refused.headers.get('access-control-allow-origin'), BROWSER_ORIGIN);
      assert.equal(refused.headers.get('access-control-expose-headers'), 'www-authenticate', 'a script can read the challenge');
    }

    // Any other origin: refused, preflight and request alike, token or not.
    const foreign = { origin: 'https://evil.example' };
    const foreignPreflight = await fetch(server.url, { method: 'OPTIONS', headers: { ...foreign, 'access-control-request-method': 'POST' } });
    assert.equal(foreignPreflight.status, 403);
    assert.equal(foreignPreflight.headers.get('access-control-allow-origin'), null);
    const foreignRequest = await rpc(server.url, 'tools/list', {}, { token, headers: foreign });
    assert.equal(foreignRequest.status, 403);
    assert.equal(foreignRequest.headers.get('access-control-allow-origin'), null);
    assert.ok(!foreignRequest.text.includes('get_profile'));

    // The SDK client itself, as it runs in a browser on the allowed origin.
    const fromBrowser = (input, init) => {
      const headers = new Headers(init?.headers);
      headers.set('origin', BROWSER_ORIGIN);
      return fetch(input, { ...init, headers });
    };
    const { client } = await world.connect(server.url, { token, fetch: fromBrowser });
    await smoke(client, { steam: false });
  });
}
