// `--tool-prefix` (TOOL_PREFIX): every tool is listed and called under the
// prefix, and the texts the server writes name the tools the same way.
import assert from 'node:assert/strict';
import { scenario } from './lib/scenario.mjs';
import { runToExit, STEAM_ID } from './lib/server.mjs';
import { callOk, callTool, TOOL_NAMES, VIEW_URIS } from './lib/smoke.mjs';

const PREFIX = 'steam_';
const PREFIXED = TOOL_NAMES.map((name) => `${PREFIX}${name}`);

/** What a client sees of the prefix, whatever the transport. */
async function prefixedSurface(client) {
  const { tools } = await client.listTools();
  assert.deepEqual(tools.map((tool) => tool.name), PREFIXED);

  // A call that needs Steam, and a round trip through storage.
  const profile = await callOk(client, tools, 'steam_get_profile');
  assert.equal(profile.structured.player.persona_name, 'Robin');
  const saved = await callOk(client, tools, 'steam_save_memory', { text: 'Nothing with jump scares' });
  const id = saved.structured.memory.id;
  const listed = await callOk(client, tools, 'steam_list_memories');
  assert.deepEqual(listed.structured.memories.map((memory) => memory.id), [id]);
  await callOk(client, tools, 'steam_delete_memory', { id });

  // The name a tool is registered under is unknown, like any other.
  await assert.rejects(
    client.callTool({ name: 'get_profile', arguments: {} }),
    (error) => error.code === -32602 && error.message.includes('unknown tool "get_profile"; tools/list has the names'),
  );

  // An error result names the tool as it was called.
  const invalid = await callTool(client, tools, 'steam_save_memory', {});
  assert.equal(invalid.isError, true);
  assert.match(invalid.text, /^Invalid arguments for steam_save_memory: /);

  // Instructions, prompts and views.
  assert.match(client.getInstructions(), /steam_get_buy_advice for "should I buy X"/);
  assert.doesNotMatch(client.getInstructions(), /[^_]get_buy_advice/);
  const prompt = await client.getPrompt({ name: 'buy-advice', arguments: { game: 'Portal 2' } });
  assert.match(prompt.messages[0].content.text, /1\. Call steam_get_buy_advice with that game/);
  assert.match(prompt.messages[0].content.text, /offer to save it with steam_save_memory/);
  for (const uri of VIEW_URIS) {
    const view = await client.readResource({ uri });
    assert.ok(view.contents[0].text.includes('<meta name="mcp-tool-prefix" content="steam_">'), uri);
  }
  return tools;
}

scenario('prefix stdio: with TOOL_PREFIX every tool is listed and called under the prefix', { steam: true }, async (world) => {
  const { client } = await world.stdio({ env: { TOOL_PREFIX: PREFIX } });
  await prefixedSurface(client);
});

scenario('prefix http: with --tool-prefix every tool is listed and called under the prefix', { steam: true }, async (world) => {
  const server = await world.http({ auth: 'none', args: ['--tool-prefix', PREFIX] });
  const { client } = await world.connect(server.url);
  await prefixedSurface(client);
  // The routing header of a call carries the listed name, and so does the log.
  assert.match(server.log(), /MCP request method="tools\/call" tool="steam_get_profile" status=200/);
  assert.match(server.log(), /every tool name starts with the configured prefix prefix=steam_/);
});

scenario('prefix: a client of an older revision gets the prefixed tools as well', { steam: true }, async (world) => {
  const { client } = await world.stdio({ era: 'legacy', args: ['--tool-prefix', PREFIX] });
  await prefixedSurface(client);
});

scenario('prefix: one that is not made of name characters stops the start', async () => {
  for (const [bad, reason] of [
    ['my steam.', 'only ASCII letters, digits, `_` and `-` are allowed'],
    ['x'.repeat(33), 'it has 33 characters and at most 32 are allowed'],
  ]) {
    const result = runToExit([], { STEAM_ID, TOOL_PREFIX: bad });
    assert.equal(result.status, 2, result.stderr);
    assert.equal(result.stdout, '');
    assert.ok(result.stderr.includes(`TOOL_PREFIX \`${bad}\` is not usable: ${reason}`), result.stderr);
  }
});
