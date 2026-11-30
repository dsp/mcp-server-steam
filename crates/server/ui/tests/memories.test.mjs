// memories.html: rendering of { memories: Memory[] } and the edit, delete, add and refresh actions.
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { FULL_CAPABILITIES, sample, startHarness, toolResult } from './harness.mjs';

const view = 'memories';
const NOW = '2026-11-29T12:00:00Z';
const lines = async (locator) => (await locator.allInnerTexts()).map((text) => text.replace(/\s+/g, ' ').trim());
const contextOf = (changes, count) => ({ content: [{ type: 'text',
  text: `The user changed their saved memories in the memories view: ${changes}. ${count} now. Call list_memories before relying on them.` }] });
const refuse = (message) => () => { throw new Error(message); };

let harness;
let data;
before(async () => { harness = await startHarness(); data = await sample('memories'); });
after(() => harness.close());

const open = (options = {}) => harness.openView({ view, structured: data, now: NOW, ...options });
const row = (v, text) => v.frame.locator('.mem').filter({ hasText: text });
const group = (v, title) => v.frame.locator('.group').filter({ has: v.frame.getByRole('heading', { name: new RegExp(`^${title}`), level: 2 }) });

test('groups memories by kind, in a fixed order, with counts', async () => {
  const v = await open();
  assert.equal(await v.frame.getByRole('heading', { level: 1 }).innerText(), 'Memories');
  assert.match(await v.frame.locator('.head').innerText(), /13 memories/);
  assert.deepEqual(await lines(v.frame.getByRole('heading', { level: 2 })), ['TASTE (4)', 'CONSTRAINTS (4)', 'GAME FEEDBACK (2)', 'NOTES (3)']);
});

test('summarises every kind of rule in plain words', async () => {
  const v = await open();
  assert.deepEqual(await lines(v.frame.locator('.summary')), [
    'Loves: Roguelike', 'Likes: Co-op', 'Dislikes: Battle Royale', 'Avoids: Horror',
    'Budget: at most €30.00', 'Discount: at least 50% off', 'Platform: Steam Deck, Verified', 'Reviews: at least 80% positive',
    'Loved: Hades', 'Not interested: Vampire Survivors',
  ]);
  assert.equal(await group(v, 'Notes').locator('.summary').count(), 0, 'notes have no rule to summarise');
});

test('summaries cover the remaining enum values and survive unknown ones', async () => {
  const memory = (id, rule) => ({ id, text: `Text of ${id}`, rule, source: 'conversation', created_at: 1786800000, updated_at: 1786800000, expires_at: null });
  const v = await open({ structured: { memories: [
    memory('a', { type: 'platform', require: 'windows' }), memory('b', { type: 'platform', require: 'mac' }),
    memory('c', { type: 'platform', require: 'linux' }), memory('d', { type: 'platform', require: 'deck_playable' }),
    memory('e', { type: 'game_feedback', app_id: 1, name: 'A', verdict: 'liked' }), memory('f', { type: 'game_feedback', app_id: 2, name: 'B', verdict: 'mixed' }),
    memory('g', { type: 'game_feedback', app_id: 3, name: 'C', verdict: 'disliked' }),
    memory('h', { type: 'budget', max_price_cents: 1999, currency: 'NOPE' }),
    memory('i', { type: 'taste', subject: 'Puzzle', sentiment: 'adores' }),
    memory('j', { type: 'max_playtime', hours: 20 }),
  ] } });
  assert.deepEqual(await lines(v.frame.locator('.summary')), [
    'Adores: Puzzle',
    'Platform: Windows', 'Platform: macOS', 'Platform: Linux', 'Platform: Steam Deck, Playable or better',
    'Budget: at most 19.99 (currency unknown)', 'Rule: Max playtime',
    'Liked: A', 'Mixed feelings: B', 'Disliked: C',
  ]);
});

test('shows the user text, dates and expiry, and the source only when it is an import', async () => {
  const v = await open();
  assert.deepEqual(await lines(row(v, 'Avoids: Horror').locator('p')), [
    'Avoids: Horror', "No horror games please, I can't stand jump scares.", 'Saved Aug 15, 2026 · edited Oct 3, 2026', '',
  ]);
  assert.deepEqual(await lines(row(v, 'Steam Deck, Verified').locator('.muted')), ['Saved Nov 18, 2026 · expires Jan 8, 2027']);
  assert.deepEqual(await lines(row(v, 'On holiday this week').locator('.muted')), ['Expired Saved Sep 21, 2026 · expired Sep 28, 2026']);
  assert.equal(await row(v, 'On holiday this week').locator('.chip').innerText(), 'Expired');
  assert.equal(await v.frame.locator('.chip').count(), 1, 'only the expired memory is flagged');
  assert.deepEqual(await lines(row(v, 'Not interested: Vampire Survivors').locator('.muted')), ['Saved Nov 10, 2026']);
  assert.deepEqual(await v.frame.locator('.mem .muted').allInnerTexts().then((all) => all.filter((text) => /imported|from chat|added here/.test(text)).length), 1,
    'only the imported memory names its source');
  // Line breaks the user typed are kept.
  assert.equal(await row(v, 'On holiday this week').locator('.text').innerText(), 'On holiday this week, so only short sessions.\nNothing that needs a mouse.');
  assert.equal(await row(v, 'Avoids: Horror').locator('time').first().getAttribute('datetime'), '2026-08-15');
});

test('edit: inline, saved with update_memory, then the model is told', async () => {
  const updated = { ...data.memories[4], text: 'My budget is 40 euros per game.', updated_at: 1795824000 };
  const v = await open({ tools: { update_memory: () => toolResult({ memory: updated }) } });
  const budget = row(v, 'Budget: at most');
  await budget.getByRole('button', { name: 'Edit' }).click();
  const input = budget.getByRole('textbox', { name: 'Memory text' });
  assert.equal(await input.inputValue(), 'My budget is 30 euros per game.');
  assert.equal(await input.evaluate((node) => node === document.activeElement), true, 'the editor takes focus');
  assert.match(await budget.innerText(), /This changes the wording only\. The rule stays "Budget: at most €30\.00"\./);
  await input.fill('  My budget is 40 euros per game.  ');
  await budget.getByRole('button', { name: 'Save' }).click();
  await v.frame.locator('#app').getByText('Saved your edit.').waitFor();

  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params), [
    { name: 'update_memory', arguments: { id: 'm_5b77c1', text: 'My budget is 40 euros per game.' } },
  ]);
  assert.deepEqual(await lines(row(v, 'Budget: at most').locator('p')), [
    'Budget: at most €30.00', 'My budget is 40 euros per game.', 'Saved Aug 23, 2026 · edited Nov 28, 2026', '',
  ]);
  assert.equal(await v.frame.locator('textarea').count(), 1, 'the inline editor is gone; only the note box remains');
  await v.settle();
  assert.deepEqual((await v.sent('ui/update-model-context')).map((message) => message.params), [
    contextOf('edited m_5b77c1 to "My budget is 40 euros per game."', '13 memories'),
  ]);
});

test('edit: accepts a bare Memory as the tool result, or none at all', async () => {
  for (const result of [toolResult({ ...data.memories[10], text: 'Weekends only.', updated_at: 1795824000 }), { content: [{ type: 'text', text: 'Updated.' }] }]) {
    const v = await open({ tools: { update_memory: () => result } });
    const note = row(v, 'I mostly play on weekends');
    await note.getByRole('button', { name: 'Edit' }).click();
    await note.getByRole('textbox').fill('Weekends only.');
    await note.getByRole('button', { name: 'Save' }).click();
    await v.frame.locator('#app').getByText('Saved your edit.').waitFor();
    assert.equal(await row(v, 'Weekends only.').locator('.text').innerText(), 'Weekends only.');
    assert.match(await row(v, 'Weekends only.').innerText(), /edited Nov 2[89], 2026/);
    await v.close();
  }
});

test('edit: cancel, unchanged text and empty text never call the server', async () => {
  const v = await open({ tools: { update_memory: refuse('must not be called') } });
  const note = row(v, 'Trying to finish');
  await note.getByRole('button', { name: 'Edit' }).click();
  await note.getByRole('textbox').fill('Something else');
  await note.getByRole('button', { name: 'Cancel' }).click();
  assert.equal(await note.locator('.text').innerText(), 'Trying to finish what I already own before buying more.');
  assert.equal(await v.frame.evaluate(() => document.activeElement.textContent), 'Edit', 'focus returns to Edit');

  await note.getByRole('button', { name: 'Edit' }).click();
  await note.getByRole('button', { name: 'Save' }).click(); // unchanged
  assert.equal(await note.getByRole('textbox').count(), 0);

  await note.getByRole('button', { name: 'Edit' }).click();
  await note.getByRole('textbox').fill('   ');
  await note.getByRole('button', { name: 'Save' }).click();
  assert.equal(await note.getByRole('alert').innerText(), 'Write something, or delete the memory instead.');
  assert.equal(await note.getByRole('textbox').getAttribute('maxlength'), '500');
  assert.equal((await v.sent('tools/call')).length, 0);
});

test('delete: asks first, says there is no undo, then calls delete_memory and tells the model', async () => {
  const v = await open({ tools: { delete_memory: () => toolResult({ deleted: true }) } });
  const horror = row(v, 'Avoids: Horror');
  await horror.getByRole('button', { name: 'Delete' }).click();
  assert.equal((await v.sent('tools/call')).length, 0, 'nothing is deleted on the first click');
  assert.match(await horror.locator('.confirm').innerText(), /Delete this memory\? It cannot be restored\./);
  assert.equal(await v.frame.evaluate(() => document.activeElement.textContent), 'Keep', 'the safe choice has focus');

  await horror.getByRole('button', { name: 'Delete for good' }).click();
  await v.frame.locator('#app').getByText('Memory deleted. This cannot be undone.').waitFor();
  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params), [{ name: 'delete_memory', arguments: { id: 'm_03e8aa' } }]);
  assert.equal(await row(v, 'Avoids: Horror').count(), 0);
  assert.match(await v.frame.locator('.head').innerText(), /12 memories/);
  assert.deepEqual(await lines(v.frame.getByRole('heading', { level: 2 })), ['TASTE (3)', 'CONSTRAINTS (4)', 'GAME FEEDBACK (2)', 'NOTES (3)']);
  assert.equal(await v.frame.getByRole('button', { name: /undo/i }).count(), 0, 'no undo is offered');
  assert.equal(await v.frame.locator('#live').innerText(), 'Memory deleted. This cannot be undone.');
  await v.settle();
  assert.deepEqual((await v.sent('ui/update-model-context')).map((message) => message.params), [
    contextOf(`deleted m_03e8aa "No horror games please, I can't stand jump scares."`, '12 memories'),
  ]);
});

test('delete: "Keep" backs out without calling the server', async () => {
  const v = await open({ tools: { delete_memory: refuse('must not be called') } });
  const hades = row(v, 'Loved: Hades');
  await hades.getByRole('button', { name: 'Delete' }).click();
  await hades.getByRole('button', { name: 'Keep' }).click();
  assert.equal(await hades.locator('.confirm').count(), 0);
  assert.equal(await hades.getByRole('button', { name: 'Delete' }).isVisible(), true);
  assert.equal(await v.frame.evaluate(() => document.activeElement.textContent), 'Delete');
  assert.equal((await v.sent('tools/call')).length, 0);
});

test('deleting the last memory of a group removes the group; the last one overall shows the empty state', async () => {
  const v = await open({ structured: { memories: [data.memories[0]] }, tools: { delete_memory: () => toolResult({}) } });
  await v.frame.getByRole('button', { name: 'Delete' }).click();
  await v.frame.getByRole('button', { name: 'Delete for good' }).click();
  await v.frame.locator('#app').getByText('Nothing saved yet').waitFor();
  assert.equal(await v.frame.locator('.group').count(), 0);
  assert.match(await v.frame.locator('.head').innerText(), /0 memories/);
  await v.settle();
  assert.match((await v.sent('ui/update-model-context')).at(-1).params.content[0].text, /0 memories now\./);
});

test('add note: save_memory with the text only, shown at once, and the model is told', async () => {
  const saved = { id: 'm_new777', text: 'Prefer games I can pause.', rule: null, source: 'ui', created_at: 1795824000, updated_at: 1795824000, expires_at: null };
  const v = await open({ tools: { save_memory: () => toolResult({ memory: saved, replaced: null }) } });
  const box = v.frame.getByRole('textbox', { name: 'Add a note' });
  assert.equal(await box.getAttribute('maxlength'), '500');
  await box.fill('  Prefer games I can pause.  ');
  assert.match(await v.frame.locator('.compose').first().innerText(), /29 \/ 500/);
  await v.frame.getByRole('button', { name: 'Add note' }).click();
  await v.frame.locator('#app').getByText('Note saved.').waitFor();

  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params), [{ name: 'save_memory', arguments: { text: 'Prefer games I can pause.' } }]);
  assert.deepEqual(await lines(group(v, 'Notes').locator('.text')).then((texts) => texts[0]), 'Prefer games I can pause.');
  assert.deepEqual(await lines(v.frame.getByRole('heading', { level: 2 })).then((titles) => titles[3]), 'NOTES (4)');
  assert.equal(await box.inputValue(), '', 'the box is cleared');
  assert.match(await v.frame.locator('.compose').first().innerText(), /0 \/ 500/);
  await v.settle();
  assert.deepEqual((await v.sent('ui/update-model-context')).map((message) => message.params), [
    contextOf('added the note "Prefer games I can pause."', '14 memories'),
  ]);
});

test('add note: Ctrl+Enter submits, an empty note does not', async () => {
  const v = await open({ tools: { save_memory: (args) => toolResult({ memory: { id: 'm_k', text: args.text, rule: null, source: 'ui', created_at: 1795824000, updated_at: 1795824000, expires_at: null }, replaced: null }) } });
  const box = v.frame.getByRole('textbox', { name: 'Add a note' });
  await v.frame.getByRole('button', { name: 'Add note' }).click();
  await box.press('Control+Enter');
  assert.equal((await v.sent('tools/call')).length, 0);
  await box.fill('Short sessions on weekdays.');
  await box.press('Control+Enter');
  await v.frame.locator('#app').getByText('Note saved.').waitFor();
  assert.deepEqual((await v.sent('tools/call')).at(-1).params.arguments, { text: 'Short sessions on weekdays.' });
});

test('add note: a save that replaces an older memory removes the old one; one without a memory triggers a refresh', async () => {
  const replacing = await open({ tools: { save_memory: () => toolResult({
    memory: { ...data.memories[11], id: 'm_fresh', text: 'Finish the backlog first.' }, replaced: data.memories[11],
  }) } });
  await replacing.frame.getByRole('textbox', { name: 'Add a note' }).fill('Finish the backlog first.');
  await replacing.frame.getByRole('button', { name: 'Add note' }).click();
  await replacing.frame.locator('#app').getByText('Note saved.').waitFor();
  assert.equal(await row(replacing, 'Trying to finish').count(), 0);
  assert.match(await replacing.frame.locator('.head').innerText(), /13 memories/);

  const fresh = { memories: [{ id: 'm_only', text: 'From the server.', rule: null, source: 'ui', created_at: 1795824000, updated_at: 1795824000, expires_at: null }] };
  const plain = await open({ tools: { save_memory: () => ({ content: [{ type: 'text', text: 'Saved.' }] }), list_memories: () => toolResult(fresh) } });
  await plain.frame.getByRole('textbox', { name: 'Add a note' }).fill('From the server.');
  await plain.frame.getByRole('button', { name: 'Add note' }).click();
  await plain.frame.locator('#app').getByText('1 memory', { exact: true }).waitFor();
  assert.deepEqual((await plain.sent('tools/call')).map((message) => message.params.name), ['save_memory', 'list_memories']);
});

test('refresh calls list_memories again with the arguments of the original call', async () => {
  const fresh = { memories: data.memories.slice(0, 2) };
  const v = await open({ input: { kind: 'taste', include_expired: true }, tools: { list_memories: () => toolResult(fresh) } });
  await v.frame.getByRole('button', { name: 'Refresh' }).click();
  await v.frame.locator('#app').getByText('2 memories').waitFor();
  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params), [{ name: 'list_memories', arguments: { kind: 'taste', include_expired: true } }]);
  assert.deepEqual(await lines(v.frame.getByRole('heading', { level: 2 })), ['TASTE (2)']);
  assert.equal(await v.frame.locator('#live').innerText(), 'Memories refreshed.');
  assert.equal((await v.sent('ui/update-model-context')).length, 0, 'a refresh changes nothing the model should hear about');
});

test('refresh that returns no list keeps what is shown and says why', async () => {
  const v = await open({ tools: { list_memories: () => ({ content: [{ type: 'text', text: 'no structured content' }] }) } });
  await v.frame.getByRole('button', { name: 'Refresh' }).click();
  await v.frame.locator('#app').getByText('That did not work: The server did not return a list.').waitFor();
  assert.match(await v.frame.locator('.head').innerText(), /13 memories/);
  assert.equal(await v.frame.getByRole('button', { name: 'Refresh' }).isVisible(), true);
});

test('changes accumulate in one model-context line, because each update replaces the last', async () => {
  const v = await open({ tools: {
    delete_memory: () => toolResult({}),
    update_memory: (args) => toolResult({ memory: { ...data.memories[0], text: args.text } }),
  } });
  await row(v, 'Loved: Hades').getByRole('button', { name: 'Delete' }).click();
  await row(v, 'Loved: Hades').getByRole('button', { name: 'Delete for good' }).click();
  await v.frame.locator('#app').getByText('Memory deleted.').waitFor();
  await row(v, 'Loves: Roguelike').getByRole('button', { name: 'Edit' }).click();
  await row(v, 'Loves: Roguelike').getByRole('textbox').fill('Roguelikes forever.');
  await row(v, 'Loves: Roguelike').getByRole('button', { name: 'Save' }).click();
  await v.frame.locator('#app').getByText('Saved your edit.').waitFor();
  await v.settle();
  assert.deepEqual((await v.sent('ui/update-model-context')).at(-1).params, contextOf(
    'deleted m_b5512d "Hades is my favourite game of the last five years."; edited m_7f3k2a to "Roguelikes forever."', '12 memories'));
});

test('everything is reachable and operable from the keyboard', async () => {
  const v = await open({ structured: { memories: [data.memories[10]] }, tools: { delete_memory: () => toolResult({}) } });
  await v.frame.locator('body').click({ position: { x: 2, y: 2 } });
  const focused = () => v.frame.evaluate(() => document.activeElement.getAttribute('aria-label') || document.activeElement.textContent || document.activeElement.id);
  const order = [];
  for (let i = 0; i < 5; i += 1) { await v.page.keyboard.press('Tab'); order.push(await focused()); }
  assert.deepEqual(order, ['Refresh', 'Add a note', 'Add note', 'Edit', 'Delete']);
  assert.equal(await v.frame.evaluate(() => getComputedStyle(document.activeElement).outlineStyle), 'solid', 'visible focus ring');
  await v.page.keyboard.press('Enter'); // Delete
  assert.equal(await focused(), 'Keep');
  await v.page.keyboard.press('Shift+Tab');
  assert.equal(await focused(), 'Delete for good');
  await v.page.keyboard.press('Space');
  await v.frame.locator('#app').getByText('Nothing saved yet').waitFor();
  assert.equal((await v.sent('tools/call')).at(-1).params.name, 'delete_memory');
});

test('host without server tools: a read-only list with a note saying so', async () => {
  const { serverTools, ...capabilities } = FULL_CAPABILITIES;
  const v = await open({ capabilities });
  assert.equal(await v.frame.getByRole('button').count(), 0, 'no Refresh, Add note, Edit or Delete');
  assert.equal(await v.frame.getByRole('textbox').count(), 0);
  assert.equal(await v.frame.locator('.readonly').innerText(), 'This app shows your memories read-only. Ask in the chat to change them.');
  assert.equal(await v.frame.locator('.summary').count(), 10, 'the memories are still shown');
});

test('with tools available there is no read-only note', async () => {
  const v = await open();
  assert.equal(await v.frame.locator('.readonly').isVisible(), false);
});

test('host refuses delete_memory: the row explains, delete disappears everywhere, edit stays', async () => {
  const v = await open({ tools: { delete_memory: refuse('The user did not allow this tool') } });
  const horror = row(v, 'Avoids: Horror');
  await horror.getByRole('button', { name: 'Delete' }).click();
  await horror.getByRole('button', { name: 'Delete for good' }).click();
  await horror.getByRole('alert').getByText('That did not work: The user did not allow this tool').waitFor();
  assert.equal(await v.frame.getByRole('button', { name: /Delete/ }).count(), 0);
  assert.equal(await v.frame.getByRole('button', { name: 'Edit' }).count(), 13);
  assert.equal(await row(v, 'Avoids: Horror').count(), 1, 'the memory is still listed');
  assert.match(await v.frame.locator('.head').innerText(), /13 memories/);
  assert.equal((await v.sent('ui/update-model-context')).length, 0);
});

test('the server reports an error on update: the row explains and the editor stays open for another try', async () => {
  const v = await open({ tools: { update_memory: () => ({ isError: true, content: [{ type: 'text', text: 'memory text contains control characters' }] }) } });
  const note = row(v, 'Trying to finish');
  await note.getByRole('button', { name: 'Edit' }).click();
  await note.getByRole('textbox').fill('New wording');
  await note.getByRole('button', { name: 'Save' }).click();
  await note.getByText('That did not work: memory text contains control characters').waitFor();
  assert.equal(await note.getByRole('textbox').inputValue(), 'New wording');
  assert.equal(await note.getByRole('button', { name: 'Save' }).isVisible(), true);
});

test('host refuses save_memory and list_memories: the note box and refresh go away, the list stays', async () => {
  const v = await open({ tools: { save_memory: refuse('no'), list_memories: refuse('no') } });
  await v.frame.getByRole('textbox', { name: 'Add a note' }).fill('A note');
  await v.frame.getByRole('button', { name: 'Add note' }).click();
  await v.frame.locator('#app').getByText('That did not work: no').waitFor();
  assert.equal(await v.frame.getByRole('textbox', { name: 'Add a note' }).count(), 0);
  await v.frame.getByRole('button', { name: 'Refresh' }).click();
  await v.frame.getByRole('button', { name: 'Refresh' }).waitFor({ state: 'hidden' });
  assert.equal(await v.frame.locator('.summary').count(), 10);
  assert.equal(await v.frame.locator('.readonly').isVisible(), false, 'edit and delete still work');
});

test('host without model-context updates: changes still work, silently', async () => {
  const { updateModelContext, ...capabilities } = FULL_CAPABILITIES;
  const v = await open({ capabilities, tools: { delete_memory: () => toolResult({}) } });
  await row(v, 'Loved: Hades').getByRole('button', { name: 'Delete' }).click();
  await row(v, 'Loved: Hades').getByRole('button', { name: 'Delete for good' }).click();
  await v.frame.locator('#app').getByText('Memory deleted.').waitFor();
  await v.settle();
  assert.equal((await v.sent('ui/update-model-context')).length, 0);
  assert.deepEqual(v.consoleErrors, []);
});

test('host rejects the model-context update: the change itself is unaffected', async () => {
  const v = await open({ tools: { delete_memory: () => toolResult({}) }, on: { 'ui/update-model-context': refuse('nope') } });
  await row(v, 'Loved: Hades').getByRole('button', { name: 'Delete' }).click();
  await row(v, 'Loved: Hades').getByRole('button', { name: 'Delete for good' }).click();
  await v.frame.locator('#app').getByText('Memory deleted. This cannot be undone.').waitFor();
  assert.equal(await row(v, 'Loved: Hades').count(), 0);
  assert.deepEqual(v.consoleErrors, []);
});

test('empty list: an invitation instead of a blank panel, and the note box still works', async () => {
  const v = await open({ structured: await sample('memories-empty') });
  assert.match(await v.frame.locator('#app').innerText(), /0 memories/);
  assert.match(await v.frame.locator('#app').innerText(), /Nothing saved yet/);
  assert.equal(await v.frame.getByRole('textbox', { name: 'Add a note' }).isVisible(), true);
});

test('at 320 px the row actions wrap under the text', async () => {
  const v = await open({ width: 352 });
  const first = v.frame.locator('.mem').first();
  const text = await first.locator('.text').boundingBox();
  const edit = await first.getByRole('button', { name: 'Edit' }).boundingBox();
  assert.ok(edit.y > text.y + text.height - 1, 'buttons sit below the text');
  assert.ok(await v.fitsWidth());
});
