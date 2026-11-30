// What every transport and every auth mode has to get right, in one place:
// the smoke subset that the HTTP, OAuth and legacy tests share with stdio.
import assert from 'node:assert/strict';
import { textOf } from './clients.mjs';
import { ROBIN } from './fake-steam.mjs';
import { assertValid, compileStrict } from './schema.mjs';

/** The tools of the server, in the order it lists them. */
export const TOOL_NAMES = [
  'get_profile',
  'get_library',
  'get_recent_activity',
  'get_taste_profile',
  'search_games',
  'get_game',
  'get_buy_advice',
  'get_wishlist',
  'find_deals',
  'recommend_games',
  'save_memory',
  'list_memories',
  'update_memory',
  'delete_memory',
  'delete_all_memories',
];

export const PROMPT_NAMES = ['buy-advice', 'what-to-play', 'backlog-review', 'deal-hunt', 'taste-interview'];
export const RESOURCE_URIS = ['steam://profile', 'steam://memories', 'steam://taste'];
export const VIEW_URIS = ['ui://steam/recommendations.html', 'ui://steam/buy-advice.html', 'ui://steam/memories.html'];
export const SKILL_NAMES = ['steam-buy-advice', 'steam-recommendations', 'steam-memories', 'steam-backlog-review'];

/** The phrase `delete_all_memories` insists on. */
export const DELETE_ALL = 'delete all my memories';

/**
 * Calls a tool and checks the contract every result keeps: one text block,
 * and structured content that is valid under the tool's declared output
 * schema (compiled strictly, by a validator that is not the SDK's).
 */
export async function callTool(client, tools, name, args = {}, options) {
  const tool = tools.find((candidate) => candidate.name === name);
  assert.ok(tool, `tools/list has ${name}`);
  const result = await client.callTool({ name, arguments: args }, options);
  const text = textOf(result);
  if (result.isError) return { isError: true, text, structured: result.structuredContent };
  assert.ok(result.structuredContent, `${name} returns structured content`);
  assertValid(compileStrict(tool.outputSchema, `${name}.outputSchema`), result.structuredContent, `${name}.structuredContent`);
  return { isError: false, text, structured: result.structuredContent };
}

/** A successful call: fails with the tool's own error text otherwise. */
export async function callOk(client, tools, name, args, options) {
  const result = await callTool(client, tools, name, args, options);
  assert.equal(result.isError, false, `${name} failed: ${result.text}`);
  return result;
}

/**
 * The smoke subset. `steam: false` leaves out what needs the stand-in for
 * Steam; `user` is the account the calls are expected to act as.
 */
export async function smoke(client, { steam = true, user = ROBIN, persona = 'Robin' } = {}) {
  // Listing.
  const { tools } = await client.listTools();
  assert.deepEqual(tools.map((tool) => tool.name), TOOL_NAMES);
  const { prompts } = await client.listPrompts();
  assert.deepEqual(prompts.map((prompt) => prompt.name), PROMPT_NAMES);
  const { resources } = await client.listResources();
  assert.deepEqual(resources.map((resource) => resource.uri), RESOURCE_URIS);

  // A tool that needs Steam, and one resource that does.
  if (steam) {
    const profile = await callOk(client, tools, 'get_profile');
    assert.equal(profile.structured.player.steam_id, user);
    assert.equal(profile.structured.player.persona_name, persona);
    assert.equal(profile.structured.library.total_games, 2);
    assert.match(profile.text, new RegExp(`^# Steam user ${user}: "${persona}"`));

    const read = await client.readResource({ uri: 'steam://profile' });
    assert.equal(read.contents.length, 1);
    assert.equal(JSON.parse(read.contents[0].text).player.steam_id, user);
  }

  // A round trip through storage.
  const saved = await callOk(client, tools, 'save_memory', {
    text: 'Nothing with jump scares',
    rule: { type: 'taste', subject: 'Horror', sentiment: 'avoid' },
  });
  const id = saved.structured.memory.id;
  const listed = await callOk(client, tools, 'list_memories');
  assert.deepEqual(listed.structured.memories.map((memory) => memory.id), [id]);
  const resource = await client.readResource({ uri: 'steam://memories' });
  assert.match(resource.contents[0].text, /Nothing with jump scares/);
  const deleted = await callOk(client, tools, 'delete_memory', { id });
  assert.match(deleted.text, new RegExp(id));
  assert.deepEqual((await callOk(client, tools, 'list_memories')).structured.memories, []);

  // A prompt.
  const prompt = await client.getPrompt({ name: 'buy-advice', arguments: { game: 'Portal 2' } });
  assert.equal(prompt.messages.length, 1);
  assert.match(prompt.messages[0].content.text, /get_buy_advice/);
  assert.match(prompt.messages[0].content.text, /"Portal 2"/);

  return { tools };
}
