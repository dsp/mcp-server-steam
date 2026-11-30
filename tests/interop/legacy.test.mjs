// Clients of the older protocol revisions: the SDK client as it comes, with
// no version pinned, which opens with the `initialize` handshake. The
// server serves them by default. Started with `--strict-protocol` it
// accepts revision 2026-07-28 only, and says clearly why it refuses.
import assert from 'node:assert/strict';
import { MODERN, rpc } from './lib/clients.mjs';
import { scenario } from './lib/scenario.mjs';
import { callOk, smoke } from './lib/smoke.mjs';

/** The newest revision with a handshake: what the SDK asks for by default. */
const LEGACY = '2025-11-25';

/** What an SDK client is told when the server does not speak its revision. */
function assertUnsupportedVersion(error) {
  assert.equal(error.constructor.name, 'UnsupportedProtocolVersionError', `${error.constructor.name}: ${error.message}`);
  assert.equal(error.code, -32022);
  assert.equal(error.message, 'Unsupported protocol version');
  assert.deepEqual(error.data, { requested: LEGACY, supported: [MODERN] }, 'the error names what was asked for and what would work');
  return true;
}

function assertLegacySession(client) {
  assert.equal(client.getProtocolEra(), 'legacy');
  assert.equal(client.getNegotiatedProtocolVersion(), LEGACY);
  assert.equal(client.getServerVersion().name, 'mcp-server-steam');
  assert.ok(client.getInstructions().length > 0, 'the handshake carries the instructions');
  assert.deepEqual(Object.keys(client.getServerCapabilities()).sort(), ['extensions', 'prompts', 'resources', 'tools']);
}

scenario('legacy stdio: a default SDK client completes the smoke subset with no option set', { steam: true }, async (world) => {
  const { client } = await world.stdio({ era: 'legacy' });
  assertLegacySession(client);
  await smoke(client);
});

scenario('legacy http: a default SDK client completes the smoke subset with no option set', { steam: true }, async (world) => {
  const server = await world.http({ auth: 'none' });
  assert.match(server.log(), /strict_protocol=false/);
  const { client, transport } = await world.connect(server.url, { era: 'legacy' });
  assertLegacySession(client);
  assert.equal(transport.sessionId, undefined, 'still no session: every request stands by itself');
  const { tools } = await smoke(client);

  // Progress reaches an older client as well.
  const progress = [];
  await callOk(client, tools, 'get_taste_profile', { depth: 'full' }, { onprogress: (update) => progress.push(update) });
  assert.ok(progress.length >= 1);

  // A client of the current revision is served by the same server, in its own terms.
  const modern = await world.connect(server.url);
  assert.equal(modern.client.getProtocolEra(), 'modern');
  assert.equal(modern.client.getNegotiatedProtocolVersion(), MODERN);
  await smoke(modern.client);
});

scenario('legacy http: with a token, a default SDK client is authenticated like any other', async (world) => {
  const token = 'interop-token-0123456789abcdef0123456789abcdef';
  const server = await world.http({ auth: 'token', tokens: [token], fake: false });
  await assert.rejects(world.connect(server.url, { era: 'legacy' }), (error) => error.status === 401 || error.constructor.name === 'UnauthorizedError');
  const { client } = await world.connect(server.url, { era: 'legacy', token });
  assertLegacySession(client);
  await smoke(client, { steam: false });
});

scenario('legacy stdio: the variable that used to switch older revisions on does not stop the server', async (world) => {
  const { client } = await world.stdio({ fake: false, era: 'legacy', env: { MCP_LEGACY_PROTOCOL: '1' } });
  assertLegacySession(client);
});

scenario('strict stdio: with --strict-protocol a default SDK client is told the version is unsupported', async (world) => {
  await assert.rejects(world.stdio({ fake: false, era: 'legacy', args: ['--strict-protocol'] }), assertUnsupportedVersion);
  // The log says the same to whoever runs the server.
  assert.match(world.logs(), /rejecting client_requested=2025-11-25/);
});

scenario('strict http: with --strict-protocol a default SDK client is told the version is unsupported', async (world) => {
  const server = await world.http({ auth: 'none', fake: false, args: ['--strict-protocol'] });
  assert.match(server.log(), /strict_protocol=true/);
  await assert.rejects(world.connect(server.url, { era: 'legacy' }), assertUnsupportedVersion);

  // On the wire: a JSON-RPC error with the versions, for the handshake ...
  const handshake = await fetch(server.url, {
    method: 'POST',
    headers: { 'content-type': 'application/json', accept: 'application/json, text/event-stream' },
    body: JSON.stringify({
      jsonrpc: '2.0',
      id: 1,
      method: 'initialize',
      params: { protocolVersion: LEGACY, capabilities: {}, clientInfo: { name: 'older-client', version: '1.0.0' } },
    }),
  });
  const answer = await handshake.json();
  assert.equal(answer.id, 1);
  assert.deepEqual(answer.error, {
    code: -32022,
    message: 'Unsupported protocol version',
    data: { requested: LEGACY, supported: [MODERN] },
  });

  // ... and for a request that states an older revision in its header.
  const stated = await rpc(server.url, 'tools/list', {}, { version: LEGACY });
  assert.equal(stated.status, 400);
  assert.equal(stated.message.error.code, -32022);
  assert.deepEqual(stated.message.error.data.supported, [MODERN]);

  // A client of the current revision is not affected.
  const { client } = await world.connect(server.url);
  await smoke(client, { steam: false });
});
