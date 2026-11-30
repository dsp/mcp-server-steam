// The three optional extensions, through the SDK's own extension clients:
// views (`io.modelcontextprotocol/ui`), skills (`/skills`) and tasks
// (`/tasks`). A client that declares them gets them; a client that declares
// nothing gets the same tools and never sees a task.
import assert from 'node:assert/strict';
import { createHash } from 'node:crypto';
import { SkillsClient } from '@modelcontextprotocol/client/ext/skills';
import { createTaskSessionFromClient, resultFromTaskOutcome } from '@modelcontextprotocol/ext-tasks/client';
import { ALL_EXTENSIONS, CLIENT_INFO, EXTENSIONS, MODERN, rawDispatch, rpc, textOf } from './lib/clients.mjs';
import { scenario } from './lib/scenario.mjs';
import { assertValid, compileStrict } from './lib/schema.mjs';
import { RESOURCE_URIS, SKILL_NAMES, smoke, TOOL_NAMES, VIEW_URIS } from './lib/smoke.mjs';

const VIEW_MIME_TYPE = 'text/html;profile=mcp-app';
const sha256 = (text) => `sha256:${createHash('sha256').update(text, 'utf8').digest('hex')}`;

/** The tasks extension client of the SDK, on top of an SDK client. */
function taskSession(client, url) {
  const dispatch = rawDispatch(url);
  const session = createTaskSessionFromClient(client, {
    endpointId: url,
    rawDispatch: dispatch,
    v2RequestFraming: { protocolVersion: MODERN, clientInfo: CLIENT_INFO, clientCapabilities: { extensions: ALL_EXTENSIONS } },
  });
  return { session, wire: dispatch.wire };
}

for (const transport of ['stdio', 'http']) {
  scenario(`extensions over ${transport}: a client with the UI extension lists and reads the three views`, async (world) => {
    const { client } = transport === 'stdio'
      ? await world.stdio({ fake: false, extensions: ALL_EXTENSIONS })
      : await world.connect((await world.http({ auth: 'none', fake: false })).url, { extensions: ALL_EXTENSIONS });

    assert.deepEqual(Object.keys(client.getServerCapabilities().extensions).sort(), [
      'io.modelcontextprotocol/skills',
      'io.modelcontextprotocol/tasks',
    ], 'the UI extension is declared by clients only');

    // Listed after the ordinary resources, for this client.
    const { resources } = await client.listResources();
    assert.deepEqual(resources.map((resource) => resource.uri), [...RESOURCE_URIS, ...VIEW_URIS]);
    const listed = resources.filter((resource) => VIEW_URIS.includes(resource.uri));
    for (const view of listed) assert.equal(view.mimeType, VIEW_MIME_TYPE, view.uri);

    // Every tool that has a view names one of the three, and each view is used.
    const { tools } = await client.listTools();
    const linked = tools.filter((tool) => tool._meta?.ui).map((tool) => [tool.name, tool._meta.ui.resourceUri]);
    assert.deepEqual(linked, [
      ['get_buy_advice', 'ui://steam/buy-advice.html'],
      ['recommend_games', 'ui://steam/recommendations.html'],
      ['list_memories', 'ui://steam/memories.html'],
    ]);

    // Readable: one self-contained HTML document each.
    for (const uri of VIEW_URIS) {
      const read = await client.readResource({ uri });
      assert.equal(read.contents.length, 1, uri);
      const [document] = read.contents;
      assert.equal(document.uri, uri);
      assert.equal(document.mimeType, VIEW_MIME_TYPE);
      assert.equal(typeof document._meta.ui.prefersBorder, 'boolean');
      assert.match(document.text, /^<!doctype html>/i);
      assert.match(document.text, /<\/html>\s*$/);
      assert.doesNotMatch(document.text, /<(script|link|img|iframe)\b[^>]*\s(src|href)=["']?https?:/i, `${uri} loads nothing from the network`);
      assert.equal(read.cacheScope, 'public', 'a view is the same for everybody');
    }
  });
}

scenario('extensions: the skills client lists the four skills and every file matches its digest', async (world) => {
  const { client } = await world.stdio({ fake: false, extensions: ALL_EXTENSIONS });
  const skills = new SkillsClient(client);
  assert.equal(skills.supported, true);

  const listing = await skills.list();
  assert.deepEqual(listing.invalid ?? [], [], 'no entry the SDK had to drop');
  assert.deepEqual(listing.skills.map((skill) => skill.frontmatter.name), SKILL_NAMES);

  for (const skill of listing.skills) {
    const { name } = skill.frontmatter;
    assert.equal(skill.uri, `skill://${name}/SKILL.md`);
    assert.ok(skill.frontmatter.description.length > 40, `${name} says when to use it`);
    assert.deepEqual(skill.resources.map((file) => file.uri), [skill.uri], `${name} is one file`);

    // The SDK's own check: size, digest and frontmatter of what is served.
    const manifest = await skills.read(skill);
    assert.equal(manifest.verified, true, name);
    assert.deepEqual(manifest.frontmatter, skill.frontmatter);
    assert.ok(manifest.body.trim().length > 500, `${name} has instructions`);

    // And the same by hand, on the bytes a plain resources/read returns.
    const read = await client.readResource({ uri: skill.uri });
    const [file] = read.contents;
    assert.equal(file.mimeType, 'text/markdown');
    assert.equal(Buffer.byteLength(file.text, 'utf8'), skill.resources[0].size, `${name}: size`);
    assert.equal(sha256(file.text), skill.resources[0].digest, `${name}: digest`);
    assert.match(file.text, new RegExp(`^---\\nname: ${name}\\n`));

    // One skill by address is the listed entry.
    assert.deepEqual((await skills.get(skill.uri)).skill, skill);
  }

  // The skills are addressable as a resource template too, for hosts that browse.
  const { resourceTemplates } = await client.listResourceTemplates();
  assert.ok(resourceTemplates.some((template) => template.uriTemplate === 'skill://{name}/SKILL.md'));

  // A skill that does not exist is an error, not an empty file.
  await assert.rejects(client.readResource({ uri: 'skill://steam-cheats/SKILL.md' }));
});

scenario('extensions: a client with the tasks extension runs the full taste profile as a task, to completion', { steam: true }, async (world) => {
  const steam = await world.steam();
  const server = await world.http({ auth: 'none' });
  const { client } = await world.connect(server.url, { extensions: ALL_EXTENSIONS });
  const { tools } = await client.listTools();
  const outputSchema = compileStrict(tools.find((tool) => tool.name === 'get_taste_profile').outputSchema, 'get_taste_profile.outputSchema');
  const { session, wire } = taskSession(client, server.url);

  // The store data is slow to arrive: the call comes back at once anyway, as a task.
  const held = steam.hold('/IStoreBrowseService/GetItems');
  const execution = await session.callTool('get_taste_profile', { depth: 'full' });
  assert.equal(execution.kind, 'task');
  const { taskId } = execution.handle;
  assert.match(taskId, /^[0-9a-f]{32,}$/, 'a task id is a capability: long and random');

  const created = wire[0].message.result;
  assert.equal(wire[0].method, 'tools/call');
  assert.equal(created.resultType, 'task');
  assert.equal(created.status, 'working');
  assert.equal(created.content, undefined, 'a task handle carries no result');
  assert.ok(created.ttlMs > 0 && created.pollIntervalMs > 0);
  assert.ok(!Number.isNaN(Date.parse(created.createdAt)));

  // Still working while Steam has not answered.
  await held.arrived;
  const polled = await rpc(server.url, 'tasks/get', { taskId }, { capabilities: { extensions: EXTENSIONS.tasks } });
  assert.equal(polled.status, 200);
  assert.equal(polled.message.result.status, 'working');
  assert.equal(polled.message.result.result, undefined);
  assert.equal(polled.message.result.resultType, 'complete');

  // Steam answers; the SDK polls the task to its end.
  held.release();
  const events = [];
  const settled = await execution.settle({ onEvent: (event) => events.push(event) });
  assert.equal(settled.outcome.status, 'completed');
  assert.deepEqual(events.filter((event) => event.type === 'task').map((event) => event.task.status), ['working', 'completed']);
  assert.ok(wire.slice(1).every((exchange) => exchange.method === 'tasks/get' && exchange.status === 200));

  // What it produced is what the tool returns inline: text and valid structured content.
  const result = resultFromTaskOutcome(settled.outcome);
  assert.notEqual(result.isError, true);
  assert.match(textOf(result), /^Taste profile as of /);
  assertValid(outputSchema, result.structuredContent, 'get_taste_profile.structuredContent (task)');
  assert.equal(result.structuredContent.coverage.complete, true);
  assert.equal(result.structuredContent.coverage.played_games, 1);

  // A finished task can be read again until it expires.
  const again = await rpc(server.url, 'tasks/get', { taskId }, { capabilities: { extensions: EXTENSIONS.tasks } });
  assert.equal(again.message.result.status, 'completed');
  assert.deepEqual(again.message.result.result.structuredContent, result.structuredContent);

  // Only work that is long becomes a task: the quick profile is answered at once.
  const quick = await session.callTool('get_taste_profile', {});
  assert.equal(quick.kind, 'immediate');
});

scenario('extensions: a task that is cancelled ends as cancelled and stops asking Steam', { steam: true }, async (world) => {
  const steam = await world.steam();
  const server = await world.http({ auth: 'none' });
  const { client } = await world.connect(server.url, { extensions: ALL_EXTENSIONS });
  const { session } = taskSession(client, server.url);
  const tasks = { capabilities: { extensions: EXTENSIONS.tasks } };

  const held = steam.hold('/IStoreBrowseService/GetItems');
  const execution = await session.callTool('get_taste_profile', { depth: 'full' });
  assert.equal(execution.kind, 'task');
  await held.arrived;

  const cancelled = await rpc(server.url, 'tasks/cancel', { taskId: execution.handle.taskId }, tasks);
  assert.equal(cancelled.status, 200);
  assert.equal(cancelled.message.error, undefined);
  await held.dropped;
  held.release();

  const settled = await execution.settle();
  assert.equal(settled.outcome.status, 'cancelled');
  const after = await rpc(server.url, 'tasks/get', { taskId: execution.handle.taskId }, tasks);
  assert.equal(after.message.result.status, 'cancelled');
  assert.equal(after.message.result.result, undefined);
});

scenario('extensions: a client that declares nothing gets the same tools, an inline result, and no task', { steam: true }, async (world) => {
  const server = await world.http({ auth: 'none' });
  const plain = await world.connect(server.url);
  const aware = await world.connect(server.url, { extensions: ALL_EXTENSIONS });

  // The same tools, to the last byte of every schema.
  const { tools } = await plain.client.listTools();
  assert.deepEqual(tools.map((tool) => tool.name), TOOL_NAMES);
  assert.deepEqual(tools, (await aware.client.listTools()).tools);

  // The whole smoke subset works without any extension; no view is listed.
  await smoke(plain.client);
  assert.deepEqual((await plain.client.listResources()).resources.map((resource) => resource.uri), RESOURCE_URIS);

  // Full depth: the answer itself, with progress on the way, and no task.
  const progress = [];
  const inline = await plain.client.callTool(
    { name: 'get_taste_profile', arguments: { depth: 'full' } },
    { onprogress: (update) => progress.push(update) },
  );
  assert.notEqual(inline.isError, true);
  assert.equal(inline.structuredContent.coverage.complete, true);
  assertValid(
    compileStrict(tools.find((tool) => tool.name === 'get_taste_profile').outputSchema, 'get_taste_profile.outputSchema'),
    inline.structuredContent,
    'get_taste_profile.structuredContent (inline)',
  );
  assert.ok(progress.length >= 1, 'a client without tasks is kept informed by progress');

  // On the wire: a complete result, nothing of a task in it.
  const raw = await rpc(server.url, 'tools/call', { name: 'get_taste_profile', arguments: { depth: 'full' } });
  assert.equal(raw.status, 200);
  assert.equal(raw.message.result.resultType, 'complete');
  assert.equal(raw.message.result.taskId, undefined);
  assert.equal(raw.message.result.status, undefined);

  // The same holds for a client that declares other extensions but not tasks.
  const uiOnly = await rpc(server.url, 'tools/call', { name: 'get_taste_profile', arguments: { depth: 'full' } }, {
    capabilities: { extensions: { ...EXTENSIONS.ui, ...EXTENSIONS.skills } },
  });
  assert.equal(uiOnly.message.result.resultType, 'complete');

  // The task methods are closed to it, with the error that says what is missing.
  const refused = await rpc(server.url, 'tasks/get', { taskId: 'anything' });
  assert.equal(refused.message.error.code, -32021);
  assert.deepEqual(refused.message.error.data.requiredCapabilities, { extensions: EXTENSIONS.tasks });
});
