// TOOL_PREFIX: a server can list its tools under a prefix. It tells the view by filling in the
// mcp-tool-prefix meta tag when it serves the document, and the view then calls, and names, the
// tools with the prefix. Without a prefix the view is the file as committed.
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { PREFIX_SLOT, VIEWS, readUi, sample, startHarness, toolResult, withToolPrefix } from './harness.mjs';

const NOW = '2026-11-29T12:00:00Z';
const PREFIX = 'steam_';

let harness;
before(async () => { harness = await startHarness(); });
after(() => harness.close());

test('every view has one empty slot for the prefix, ahead of its script', async () => {
  for (const view of VIEWS) {
    const html = await readUi(`${view}.html`);
    assert.equal(html.split(PREFIX_SLOT).length - 1, 1, `${view}: one slot`);
    assert.ok(html.indexOf(PREFIX_SLOT) < html.indexOf('<script'), `${view}: the slot is in the head`);
    assert.equal(withToolPrefix(html, ''), html, `${view}: no prefix, no change`);
    const served = withToolPrefix(html, PREFIX);
    assert.equal(served.length, html.length + PREFIX.length, `${view}: only the slot changes`);
    assert.ok(served.includes('<meta name="mcp-tool-prefix" content="steam_">'), view);
  }
});

test('memories: tools are called, and named to the model, with the prefix', async () => {
  const data = await sample('memories');
  const saved = { id: 'm_new777', text: 'Prefer games I can pause.', rule: null, source: 'ui', created_at: 1795824000, updated_at: 1795824000, expires_at: null };
  const v = await harness.openView({
    view: 'memories', structured: data, now: NOW, toolPrefix: PREFIX,
    tools: {
      steam_save_memory: () => toolResult({ memory: saved, replaced: null }),
      steam_list_memories: () => toolResult({ memories: data.memories }),
      steam_delete_memory: () => toolResult({}),
    },
  });
  await v.frame.getByRole('textbox', { name: 'Add a note' }).fill('Prefer games I can pause.');
  await v.frame.getByRole('button', { name: 'Add note' }).click();
  await v.frame.locator('#app').getByText('Note saved.').waitFor();
  await v.frame.getByRole('button', { name: 'Refresh' }).click();
  await v.settle();

  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params), [
    { name: 'steam_save_memory', arguments: { text: 'Prefer games I can pause.' } },
    { name: 'steam_list_memories', arguments: {} },
  ]);
  const told = (await v.sent('ui/update-model-context')).map((message) => message.params.content[0].text);
  assert.ok(told.length >= 1);
  assert.match(told[0], /Call steam_list_memories before relying on them\.$/);
  // The controls are there: what the host offers is asked about the tool, not about its listed name.
  assert.equal(await v.frame.getByRole('button', { name: 'Edit' }).first().isVisible(), true);
  assert.deepEqual(v.consoleErrors, []);
});

test('recommendations: "Not interested" and its undo call the prefixed tools', async () => {
  const data = await sample('recommendations');
  const v = await harness.openView({
    view: 'recommendations', structured: data, now: NOW, toolPrefix: PREFIX,
    tools: {
      steam_save_memory: () => toolResult({ memory: { id: 'm_feedback1' } }),
      steam_delete_memory: () => toolResult({}),
    },
  });
  await v.frame.getByRole('button', { name: /^Not interested/ }).first().click();
  await v.frame.getByRole('button', { name: /^Undo/ }).first().click();
  await v.settle();
  const calls = (await v.sent('tools/call')).map((message) => message.params);
  assert.deepEqual(calls.map((call) => call.name), ['steam_save_memory', 'steam_delete_memory']);
  assert.deepEqual(calls[1].arguments, { id: 'm_feedback1' });
  assert.deepEqual(v.consoleErrors, []);
});

test('a view served without a prefix calls the tools by their own names', async () => {
  const data = await sample('memories');
  const v = await harness.openView({
    view: 'memories', structured: data, now: NOW,
    tools: { list_memories: () => toolResult({ memories: data.memories }) },
  });
  await v.frame.getByRole('button', { name: 'Refresh' }).click();
  await v.settle();
  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params.name), ['list_memories']);
});

test('a slot that holds anything but name characters is not taken over as it is', async () => {
  // The server only ever writes a validated prefix. A document that was tampered with on the way
  // still cannot make the view send a tool name with other characters in it.
  const data = await sample('memories');
  const v = await harness.openView({
    view: 'memories', structured: data, now: NOW, toolPrefix: 'a b/c.',
    tools: { abclist_memories: () => toolResult({ memories: data.memories }) },
  });
  await v.frame.getByRole('button', { name: 'Refresh' }).click();
  await v.settle();
  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params.name), ['abclist_memories']);
});
