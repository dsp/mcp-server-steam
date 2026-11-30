// The binary under test: that there is one, and that it is the kind this
// suite can test completely.
import assert from 'node:assert/strict';
import { test } from 'node:test';
import { binary, BINARY_VAR, PLAIN_BINARY_VAR, plainBinaryAllowed, runToExit, STEAM_ID, withoutFakes } from './lib/server.mjs';

const OVERRIDES = [
  'STEAM_MCP_INTEROP_STEAM_WEB_API_URL',
  'STEAM_MCP_INTEROP_STEAM_STORE_URL',
  'STEAM_MCP_INTEROP_ITAD_URL',
  'STEAM_MCP_INTEROP_STEAM_OPENID_URL',
];

test('binary: there is a server binary, and it answers --version', () => {
  const { path, version } = binary();
  assert.match(version, /^mcp-server-steam \d+\.\d+\.\d+/, `${path} --version`);
});

test('binary: it is an interop build, so nothing of the suite is left out', (t) => {
  const refusal = withoutFakes();
  if (!refusal) return;
  if (plainBinaryAllowed()) {
    t.skip(`${PLAIN_BINARY_VAR} is set: only what needs no stand-in for Steam runs. ${refusal}`);
    return;
  }
  assert.fail(
    `${refusal} Everything that needs Steam or the sign-in through Steam was skipped. To run only the rest against `
    + `this binary on purpose, set ${PLAIN_BINARY_VAR}=1; to test another binary, set ${BINARY_VAR}.`,
  );
});

test('binary: an interop build accepts stand-ins on this machine only', { skip: withoutFakes() }, () => {
  for (const name of OVERRIDES) {
    for (const [elsewhere, reason] of [
      ['https://steam.example.com', 'must be an http URL on a loopback address'],
      ['http://192.0.2.1:8080', 'must be an http URL on a loopback address'],
      ['https://127.0.0.1:8443', 'must be an http URL on a loopback address'],
      ['http://user:secret@127.0.0.1:1', 'must not carry credentials'],
    ]) {
      const refused = runToExit([], { STEAM_ID, [name]: elsewhere });
      assert.equal(refused.status, 1, `${name}=${elsewhere}: ${refused.stderr}`);
      assert.ok(refused.stderr.includes(`${name} ${reason}`), `${name}=${elsewhere}: ${refused.stderr}`);
      assert.equal(refused.stdout, '');
    }
  }
});

test('binary: a release build does not look at the override variables', { skip: binary().interop && 'the binary under test is an interop build' }, () => {
  // Stdin is closed, so a server that starts also ends: status 0, and not a word about the variables.
  for (const name of OVERRIDES) {
    const run = runToExit([], { STEAM_ID, [name]: 'https://steam.example.com' });
    assert.equal(run.status, 0, `${name}: ${run.stderr}`);
    assert.ok(!run.stderr.includes('STEAM_MCP_INTEROP'), run.stderr);
  }
});
