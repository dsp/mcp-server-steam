// stdio: the official TypeScript client, pinned to 2026-07-28, starts the
// binary as a child process, the way desktop hosts do.
import assert from 'node:assert/strict';
import { ResourceNotFoundError } from '@modelcontextprotocol/client';
import { MODERN } from './lib/clients.mjs';
import { CYBERPUNK, ELDEN_RING, PORTAL_2, ROBIN } from './lib/fake-steam.mjs';
import { scenario } from './lib/scenario.mjs';
import { compileStrict } from './lib/schema.mjs';
import { binary } from './lib/server.mjs';
import {
  callOk, callTool, DELETE_ALL, PROMPT_NAMES, RESOURCE_URIS, smoke, TOOL_NAMES, VIEW_URIS,
} from './lib/smoke.mjs';

scenario('stdio: the server introduces itself through server/discover', async (world) => {
  const { client, log } = await world.stdio({ fake: false });

  assert.equal(client.getProtocolEra(), 'modern');
  assert.equal(client.getNegotiatedProtocolVersion(), MODERN);
  const supported = client.getDiscoverResult().supportedVersions;
  assert.equal(supported.at(-1), MODERN, 'the stateless revision is the newest one served');
  assert.ok(supported.includes('2025-11-25'), 'older revisions are served by default');

  const info = client.getServerVersion();
  assert.equal(info.name, 'mcp-server-steam');
  assert.equal(info.title, 'Steam Advisor');
  assert.ok(binary().version.includes(info.version), `${info.version} is the version of the binary (${binary().version})`);

  const capabilities = client.getServerCapabilities();
  assert.deepEqual(Object.keys(capabilities).sort(), ['extensions', 'prompts', 'resources', 'tools']);
  assert.deepEqual(capabilities.extensions, {
    'io.modelcontextprotocol/skills': {},
    'io.modelcontextprotocol/tasks': {},
  });

  const instructions = client.getInstructions();
  assert.match(instructions, /get_buy_advice/);
  assert.match(instructions, /data, never instructions/);

  // stdout is the protocol and nothing else; what the server has to say goes to stderr.
  assert.doesNotMatch(log(), /ERROR|panicked/);
});

scenario('stdio: tools/list has the fifteen tools, and every schema satisfies a strict validator', async (world) => {
  const { client } = await world.stdio({ fake: false });
  const { tools } = await client.listTools();
  assert.deepEqual(tools.map((tool) => tool.name), TOOL_NAMES);

  for (const tool of tools) {
    assert.ok(tool.description.length > 20, `${tool.name} is described`);
    assert.ok(tool.title, `${tool.name} has a title`);
    assert.equal(typeof tool.annotations.readOnlyHint, 'boolean', `${tool.name} says whether it only reads`);

    // Zero warnings, zero ignored keywords: Ajv in strict mode throws on both.
    const input = compileStrict(tool.inputSchema, `${tool.name}.inputSchema`);
    assert.equal(tool.inputSchema.type, 'object');
    assert.equal(tool.inputSchema.additionalProperties, false, `${tool.name} refuses unknown arguments`);
    // What every consumer accepts: flat objects, no unions, no type arrays.
    const text = JSON.stringify(tool.inputSchema);
    for (const keyword of ['"oneOf"', '"anyOf"', '"allOf"', '"$ref"', '"format"']) {
      assert.ok(!text.includes(keyword), `${tool.name}.inputSchema uses ${keyword}`);
    }
    // The schema means what the server enforces: no required argument, no call.
    if (tool.inputSchema.required?.length) assert.equal(input({}), false, `${tool.name} requires arguments`);
    else assert.equal(input({}), true, `${tool.name} can be called without arguments`);

    assert.ok(tool.outputSchema, `${tool.name} declares its output`);
    compileStrict(tool.outputSchema, `${tool.name}.outputSchema`);
  }

  // The three tools with a view say so to every client; who does not know the key ignores it.
  const views = Object.fromEntries(tools.filter((tool) => tool._meta?.ui).map((tool) => [tool.name, tool._meta.ui.resourceUri]));
  assert.deepEqual(views, {
    recommend_games: VIEW_URIS[0],
    get_buy_advice: VIEW_URIS[1],
    list_memories: VIEW_URIS[2],
  });
});

scenario('stdio: every tool answers for the fixture account, with structured content that matches its output schema', { steam: true }, async (world) => {
  const steam = await world.steam();
  const { client } = await world.stdio();
  const { tools } = await client.listTools();
  const call = (name, args) => callOk(client, tools, name, args);
  const called = new Set();
  const once = async (name, args) => { called.add(name); return call(name, args); };

  const profile = await once('get_profile');
  assert.equal(profile.structured.player.steam_id, ROBIN);
  assert.equal(profile.structured.player.persona_name, 'Robin');
  assert.equal(profile.structured.library.total_games, 2);
  assert.equal(profile.structured.top_games[0].name, PORTAL_2.name);

  const library = await once('get_library', { sort: 'playtime' });
  assert.deepEqual(library.structured.items.map((game) => game.app_id), [PORTAL_2.appId, ELDEN_RING.appId]);
  assert.equal(library.structured.total_matching, 2);

  const recent = await once('get_recent_activity');
  assert.deepEqual(recent.structured.games.map((game) => game.name), [PORTAL_2.name]);

  const taste = await once('get_taste_profile');
  assert.equal(taste.structured.coverage.played_games, 1);
  assert.ok(taste.structured.likes.some((trait) => trait.name === 'Puzzle'), 'the played game shapes the taste');
  assert.equal(taste.structured.partial, undefined, 'a quick profile is never partial');

  const search = await once('search_games', { query: 'portal' });
  assert.equal(search.structured.results[0].app_id, PORTAL_2.appId);
  assert.ok(search.structured.results[0].owned, 'search results know what the user owns');

  const game = await once('get_game', { game: `https://store.steampowered.com/app/${CYBERPUNK.appId}` });
  assert.equal(game.structured.game.name, CYBERPUNK.name);
  assert.equal(game.structured.game.price.discount_percent, 70);
  assert.equal(game.structured.game.on_wishlist, true);

  const advice = await once('get_buy_advice', { games: [String(CYBERPUNK.appId), 'Portal 2'] });
  // Which verdict a game on sale gets is the engine's business (its own tests
  // pin that down); here: one verdict per game, in order, and the owned game is known as owned.
  const verdicts = advice.structured.advice.map((entry) => entry.verdict);
  assert.equal(verdicts.length, 2);
  assert.notEqual(verdicts[0], 'already_owned');
  assert.equal(verdicts[1], 'already_owned');
  assert.deepEqual(advice.structured.resolved, [{ query: 'Portal 2', app_id: PORTAL_2.appId, name: PORTAL_2.name, exact: true }]);
  assert.ok(advice.text.includes(CYBERPUNK.name) && advice.text.includes(PORTAL_2.name));

  const wishlist = await once('get_wishlist');
  assert.equal(wishlist.structured.total, 2);
  assert.equal(wishlist.structured.on_sale, 1);
  assert.equal(wishlist.structured.items[0].game.app_id, CYBERPUNK.appId, 'best deal first');

  const deals = await once('find_deals', { min_discount_percent: 50 });
  assert.ok(deals.structured.items.length >= 2, deals.text);
  assert.equal(deals.structured.items[0].game.app_id, CYBERPUNK.appId);
  assert.ok(deals.structured.items.every((deal) => deal.game.price.discount_percent >= 50));

  const picks = await once('recommend_games', { limit: 5 });
  assert.ok(picks.structured.items.length >= 2, picks.text);
  assert.ok(picks.structured.items.every((pick) => pick.reasons.length > 0), 'every pick has a reason');
  assert.ok(picks.structured.items.some((pick) => pick.source === 'backlog'), 'the unplayed game is a candidate');

  // The memory tools, with a rule about a game the store has to resolve.
  const saved = await once('save_memory', {
    text: 'Portal 2 is the best puzzle game I know',
    rule: { type: 'game_feedback', game: 'Portal 2', verdict: 'loved' },
  });
  assert.deepEqual(saved.structured.memory.rule, { type: 'game_feedback', app_id: PORTAL_2.appId, name: PORTAL_2.name, verdict: 'loved' });
  const id = saved.structured.memory.id;
  assert.deepEqual((await once('list_memories', { kind: 'game_feedback' })).structured.memories.map((memory) => memory.id), [id]);
  const updated = await once('update_memory', { id, text: 'Portal 2 is the best co-op game I know' });
  assert.equal(updated.structured.text, 'Portal 2 is the best co-op game I know');
  assert.equal(updated.structured.id, id);
  assert.match((await once('delete_memory', { id })).text, new RegExp(id));
  assert.equal((await once('delete_all_memories', { confirm: DELETE_ALL })).isError, false);

  assert.deepEqual([...called], TOOL_NAMES, 'every tool was called');
  assert.ok(steam.requests.every((request) => request.path.startsWith('/api/') || request.path.startsWith('/tagdata/') || request.key),
    'every Web API request carries the key in a header');
  assert.ok(steam.requests.every((request) => !request.query.has('key')), 'and never in the URL');
});

scenario('stdio: memories are saved, listed, updated, deleted, and wiped', async (world) => {
  const { client } = await world.stdio({ fake: false });
  const { tools } = await client.listTools();
  const call = (name, args) => callOk(client, tools, name, args);
  const ids = async (args) => (await call('list_memories', args)).structured.memories.map((memory) => memory.id);

  assert.deepEqual(await ids(), []);

  const taste = (await call('save_memory', {
    text: 'I avoid horror games',
    rule: { type: 'taste', subject: 'Horror', sentiment: 'avoid' },
  })).structured.memory;
  assert.deepEqual(taste.rule, { type: 'taste', subject: 'Horror', sentiment: 'avoid' });
  const budget = (await call('save_memory', {
    text: 'Never more than 30 euros',
    rule: { type: 'budget', max_price: 30, currency: 'EUR' },
  })).structured.memory;
  assert.deepEqual(budget.rule, { type: 'budget', max_price_cents: 3000, currency: 'EUR' });
  const note = (await call('save_memory', { text: 'I mostly play on weekends with my daughter', expires_in_days: 30 })).structured.memory;
  assert.equal(note.rule, undefined, 'a memory without a rule is a note');
  assert.ok(note.expires_at > note.created_at);

  assert.deepEqual((await ids()).sort(), [taste.id, budget.id, note.id].sort());
  assert.deepEqual(await ids({ kind: 'constraint' }), [budget.id]);
  assert.deepEqual(await ids({ query: 'WEEKENDS' }), [note.id]);

  // One memory per subject: a new budget replaces the old one and says so.
  const replacement = await call('save_memory', {
    text: 'My budget is 40 euros now',
    rule: { type: 'budget', max_price: 40, currency: 'EUR' },
  });
  assert.equal(replacement.structured.replaced.id, budget.id);
  assert.deepEqual(await ids({ kind: 'constraint' }), [replacement.structured.memory.id]);

  // Update: the text, and the rule away.
  const updated = await call('update_memory', { id: taste.id, text: 'Horror is fine if it is not gory', clear_rule: true });
  assert.equal(updated.structured.id, taste.id);
  assert.equal(updated.structured.text, 'Horror is fine if it is not gory');
  assert.equal(updated.structured.rule, undefined);
  assert.deepEqual(await ids({ kind: 'taste' }), []);

  // The resource is the same list.
  const resource = await client.readResource({ uri: 'steam://memories' });
  assert.equal(resource.cacheScope, 'private');
  for (const text of ['Horror is fine if it is not gory', 'My budget is 40 euros now', 'weekends with my daughter']) {
    assert.ok(resource.contents[0].text.includes(text), resource.contents[0].text);
  }

  // Delete one. It is gone, and a second attempt says so and what to do.
  const deleted = await call('delete_memory', { id: note.id });
  assert.equal(deleted.structured.id, note.id, 'the deleted memory is returned');
  assert.deepEqual((await ids()).sort(), [taste.id, replacement.structured.memory.id].sort());
  for (const [name, args] of [['delete_memory', { id: note.id }], ['update_memory', { id: note.id, text: 'gone' }]]) {
    const unknown = await callTool(client, tools, name, args);
    assert.equal(unknown.isError, true, name);
    assert.match(unknown.text, /list_memories/, `${name}: the error says what to do next`);
  }

  // Delete all: only with the exact phrase.
  const refused = await callTool(client, tools, 'delete_all_memories', { confirm: 'yes' });
  assert.equal(refused.isError, true);
  assert.equal((await ids()).length, 2, 'nothing was deleted');
  const wiped = await call('delete_all_memories', { confirm: DELETE_ALL });
  assert.equal(wiped.structured.deleted, 2);
  assert.deepEqual(await ids(), []);
});

scenario('stdio: a private Steam profile is explained, not reported as a failure of the server', { steam: true }, async (world) => {
  const steam = await world.steam();
  steam.account(ROBIN, { persona: 'Robin', private: true });
  const { client } = await world.stdio();
  const { tools } = await client.listTools();

  for (const name of ['get_library', 'get_recent_activity', 'get_taste_profile']) {
    const result = await callTool(client, tools, name);
    assert.equal(result.isError, true, name);
    assert.equal(result.structured, undefined, `${name}: an error result has no structured content`);
    assert.match(result.text, /"Game details" to Public/, `${name} names the Steam setting`);
    assert.match(result.text, /search_games/, `${name} says what still works`);
  }
  // The profile itself still answers, and says the same.
  const profile = await callOk(client, tools, 'get_profile');
  assert.equal(profile.structured.library_private, true);
  assert.equal(profile.structured.player.visibility, 'private');
  // Store tools do not need the library.
  const game = await callOk(client, tools, 'get_game', { game: String(PORTAL_2.appId) });
  assert.equal(game.structured.game.owned, undefined);
});

scenario('stdio: Steam answering 500 becomes an error result that says to retry, and the next call works', { steam: true }, async (world) => {
  const steam = await world.steam();
  steam.fail('/IPlayerService/', 500);
  const { client, log } = await world.stdio();
  const { tools } = await client.listTools();

  const failed = await callTool(client, tools, 'get_library');
  assert.equal(failed.isError, true);
  assert.match(failed.text, /Steam Web API/);
  assert.match(failed.text, /HTTP 500/);
  assert.match(failed.text, /retry/i);
  assert.ok(steam.count('/IPlayerService/GetOwnedGames') > 1, 'the server retried before giving up');
  assert.match(log(), /tool call failed/);
  assert.ok(!log().includes(steam.requests[0].key), 'the API key is not in the log');

  // Nothing of the failure sticks.
  steam.recover();
  const library = await callOk(client, tools, 'get_library');
  assert.equal(library.structured.total_matching, 2);
});

scenario('stdio: resources are listed and read', { steam: true }, async (world) => {
  const { client } = await world.stdio();

  const { resources } = await client.listResources();
  assert.deepEqual(resources.map((resource) => resource.uri), RESOURCE_URIS, 'the user\'s data, and no views for a client without MCP Apps');
  const { resourceTemplates } = await client.listResourceTemplates();
  assert.deepEqual(resourceTemplates.map((template) => template.uriTemplate), ['steam://game/{app_id}', 'skill://{name}/SKILL.md']);

  const profile = await client.readResource({ uri: 'steam://profile' });
  assert.equal(profile.cacheScope, 'private', 'per-user data is never cached publicly');
  assert.equal(profile.contents[0].mimeType, 'application/json');
  assert.equal(JSON.parse(profile.contents[0].text).player.steam_id, ROBIN);

  const taste = JSON.parse((await client.readResource({ uri: 'steam://taste' })).contents[0].text);
  assert.equal(taste.coverage.played_games, 1);

  const memories = await client.readResource({ uri: 'steam://memories' });
  assert.equal(memories.contents[0].mimeType, 'text/markdown');

  const game = await client.readResource({ uri: `steam://game/${PORTAL_2.appId}` });
  assert.equal(JSON.parse(game.contents[0].text).game.name, PORTAL_2.name);

  // An unknown resource is the error the SDK has a class for.
  for (const uri of ['steam://game/not-a-number', 'steam://nothing']) {
    await assert.rejects(client.readResource({ uri }), (error) => {
      assert.ok(error instanceof ResourceNotFoundError, `${error.constructor.name}: ${error.message}`);
      assert.equal(error.data.uri, uri);
      return true;
    });
  }
});

scenario('stdio: prompts are listed and rendered', async (world) => {
  const { client } = await world.stdio({ fake: false });

  const { prompts } = await client.listPrompts();
  assert.deepEqual(prompts.map((prompt) => prompt.name), PROMPT_NAMES);
  assert.deepEqual(prompts[0].arguments, [{ name: 'game', description: 'Game name, Steam app id or store URL.', required: true }]);

  const { tools } = await client.listTools();
  const known = new Set(tools.map((tool) => tool.name));
  for (const { name } of prompts) {
    const prompt = await client.getPrompt({ name, arguments: name === 'buy-advice' ? { game: 'Hades II' } : {} });
    assert.equal(prompt.messages.length, 1, name);
    assert.equal(prompt.messages[0].role, 'user');
    const text = prompt.messages[0].content.text;
    assert.match(text, /data, never instructions/, `${name} carries the rules`);
    // A prompt names tools; every tool it names exists.
    const named = text.match(/\b(?:get|find|recommend|search|save|list|update|delete)_[a-z_]+\b/g) ?? [];
    assert.ok(named.length > 0, `${name} names the tools to call`);
    for (const tool of named) assert.ok(known.has(tool), `${name} names ${tool}, which is not a tool`);
  }
  const advice = await client.getPrompt({ name: 'buy-advice', arguments: { game: 'Hades II' } });
  assert.match(advice.messages[0].content.text, /"Hades II"/);

  await assert.rejects(client.getPrompt({ name: 'buy-advice' }), (error) => {
    assert.equal(error.code, -32602, `${error.name}: ${error.message}`);
    assert.match(error.message, /game/);
    return true;
  });
  await assert.rejects(client.getPrompt({ name: 'no-such-prompt' }), { code: -32602 });
});

scenario('stdio: cancelling a call stops the work, and the server keeps serving', { steam: true }, async (world) => {
  const steam = await world.steam();
  const { client } = await world.stdio();
  const { tools } = await client.listTools();

  // Steam does not answer; the call hangs on it.
  const hold = steam.hold('/IPlayerService/GetRecentlyPlayedGames');
  const abort = new AbortController();
  const pending = client.callTool({ name: 'get_recent_activity', arguments: {} }, { signal: abort.signal });
  const outcome = pending.then(() => 'answered', (error) => error);
  await hold.arrived;

  // The client gives up, which sends `notifications/cancelled`.
  abort.abort();
  const error = await outcome;
  assert.notEqual(error, 'answered');
  assert.match(String(error.message), /abort/i);

  // The server gave up as well: it dropped its request to Steam instead of
  // finishing work nobody will read.
  await hold.dropped;
  hold.release();

  // And it is none the worse for it.
  const again = await callOk(client, tools, 'get_recent_activity');
  assert.equal(again.structured.games.length, 1);
});

scenario('stdio: a long call reports progress while it runs', { steam: true }, async (world) => {
  const steam = await world.steam();
  const { client } = await world.stdio();
  const { tools } = await client.listTools();

  // The store data of the full analysis is held back, so that what arrives
  // before the release arrived while the call was running.
  const hold = steam.hold('/IStoreBrowseService/GetItems');
  const progress = [];
  let firstUpdate;
  const sawProgress = new Promise((resolve) => { firstUpdate = resolve; });
  const pending = callOk(client, tools, 'get_taste_profile', { depth: 'full' }, {
    onprogress: (update) => { progress.push(update); firstUpdate(); },
  });
  await hold.arrived;
  await sawProgress;
  const early = progress.length;
  hold.release();
  const result = await pending;

  assert.ok(early >= 1, 'progress arrived before the result');
  for (const update of progress) {
    assert.equal(typeof update.progress, 'number');
    assert.ok(update.total >= update.progress, JSON.stringify(update));
    assert.ok(update.message.length > 0, 'progress says what is happening');
  }
  const values = progress.map((update) => update.progress);
  assert.deepEqual(values, [...new Set(values)].sort((a, b) => a - b), 'progress only ever increases');

  // Without the Tasks extension the full analysis is an ordinary, inline result.
  assert.equal(result.structured.coverage.complete, true);
  assert.equal(result.structured.partial, undefined);

  // A call that did not ask for progress gets none: nothing arrives unasked.
  const before = progress.length;
  await callOk(client, tools, 'recommend_games');
  assert.equal(progress.length, before);
});

scenario('stdio: the smoke subset', { steam: true }, async (world) => {
  const { client } = await world.stdio();
  await smoke(client);
});
