// recommendations.html: rendering of a RecommendationSet and the three card actions.
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { FULL_CAPABILITIES, sample, startHarness, toolResult } from './harness.mjs';

const view = 'recommendations';
const CARDS = ['Hades II', 'Disco Elysium - The Final Cut', 'Outer Wilds', 'Deep Rock Galactic', 'Warframe', 'Lanternfall', 'Untitled Prototype'];
const savedMemory = (id = 'm_new001') => toolResult({
  memory: { id, text: 'Not interested in Hades II', rule: { type: 'game_feedback', app_id: 1145350, name: 'Hades II', verdict: 'not_interested' },
    source: 'ui', created_at: 1796000000, updated_at: 1796000000, expires_at: null },
  replaced: null,
});
const contextText = (names) => ({ content: [{ type: 'text', text: names } ] });
const lines = async (locator) => (await locator.allInnerTexts()).map((text) => text.replace(/\s+/g, ' ').trim());

let harness;
let data;
before(async () => { harness = await startHarness(); data = await sample('recommendations'); });
after(() => harness.close());

const open = (options = {}) => harness.openView({ view, structured: data, ...options });
const card = (v, index) => v.frame.locator('.card').nth(index);

test('renders one card per recommendation, in order', async () => {
  const v = await open();
  assert.deepEqual(await lines(v.frame.locator('.card h2')), CARDS);
  assert.equal(await v.frame.getByRole('heading', { level: 1 }).innerText(), 'Recommended for you');
  assert.match(await v.frame.locator('.head').innerText(), /7 games/);
  assert.deepEqual(await lines(v.frame.locator('.card .label')), ['STORE', 'BACKLOG', 'WISHLIST', 'STORE', 'SIMILAR', 'WISHLIST', 'SIMILAR']);
  assert.deepEqual(await lines(v.frame.locator('.card .score b')), ['93', '88', '84', '76', '64', '58', '41']);
});

test('prices: discount badge with the regular price struck through, plain, free, unreleased and missing', async () => {
  const v = await open();
  const price = (index) => card(v, index).locator('.price');
  assert.equal(await price(0).locator('.off').innerText(), '−20%');
  assert.equal(await price(0).locator('s').innerText(), '€29.99');
  assert.equal(await price(0).locator('b').innerText(), '€23.99');
  assert.equal(await price(0).locator('s').evaluate((node) => getComputedStyle(node).textDecorationLine), 'line-through');
  assert.equal((await price(0).innerText()).replace(/\s+/g, ' '), '−20% regular price €29.99 now €23.99', 'reads sensibly without styling');

  assert.equal(await price(1).innerText(), '€39.99');
  assert.equal(await price(1).locator('.off, s').count(), 0, 'no badge without a discount');
  assert.equal(await price(3).locator('.off').innerText(), '−67%');
  assert.equal(await price(4).innerText(), 'Free');
  assert.equal(await price(5).innerText(), 'Not priced yet');
  assert.equal(await price(6).innerText(), 'No price listed');
});

test('reviews, tags, badges, reasons, cautions and similar played games', async () => {
  const v = await open();
  assert.match(await card(v, 0).innerText(), /94% positive · 61,204 reviews/);
  assert.match(await card(v, 5).innerText(), /No reviews yet/);
  assert.match(await card(v, 6).innerText(), /No reviews yet/);

  assert.deepEqual(await lines(card(v, 0).getByRole('list', { name: 'Tags' }).getByRole('listitem')),
    ['Action Roguelike', 'Hack and Slash', 'Mythology', 'Roguelite', 'Female Protagonist', 'Dungeon Crawler']);
  assert.equal(await card(v, 6).getByRole('list', { name: 'Tags' }).count(), 0);

  const badges = (index) => lines(card(v, index).getByRole('list', { name: 'Status' }).getByRole('listitem'));
  assert.deepEqual(await badges(1), ['Owned · 0.4 h played']);
  assert.deepEqual(await badges(2), ['On wishlist']);
  assert.deepEqual(await badges(5), ['On wishlist', 'Coming soon']);
  assert.equal(await card(v, 0).getByRole('list', { name: 'Status' }).count(), 0);

  assert.deepEqual(await lines(card(v, 1).locator('.why .for')), ['Reason: Already in your library and barely started', 'Reason: Story-rich RPGs account for 31% of your playtime']);
  assert.deepEqual(await lines(card(v, 1).locator('.why .against')), ['Caution: Long: expect 30 hours or more for one playthrough']);
  assert.equal(await card(v, 6).locator('.why').count(), 0);

  assert.match(await card(v, 0).innerText(), /Because you played Hades \(212\.4 h\), Dead Cells \(64\.1 h\)/);
  assert.match(await card(v, 4).innerText(), /Because you played Destiny 2 \(37\.0 h\)/, 'hours always carry one decimal');
});

test('caps tags at six even when the server sends more', async () => {
  const more = structuredClone(data);
  more.items[0].game.tags = ['a', 'b', 'c', 'd', 'e', 'f', 'g', 'h'];
  const v = await open({ structured: more });
  assert.equal(await card(v, 0).getByRole('list', { name: 'Tags' }).getByRole('listitem').count(), 6);
});

test('artwork comes from the allow-list; a missing image leaves a placeholder', async () => {
  const v = await open();
  await v.settle(300);
  const sources = await v.frame.locator('.card img').evaluateAll((images) => images.map((img) => img.src));
  assert.deepEqual(sources, [1145350, 632470, 753640, 548430, 230410].map((id) => `https://shared.akamai.steamstatic.com/store_item_assets/steam/apps/${id}/header.jpg`));
  assert.deepEqual(await v.frame.locator('.card img').evaluateAll((images) => images.map((img) => img.alt)), ['', '', '', '', ''], 'artwork is decorative');
  assert.equal(await card(v, 5).locator('.art').innerText(), 'No artwork');
  // Every card keeps the same artwork box, so the grid stays even.
  const heights = await v.frame.locator('.card .art').evaluateAll((boxes) => boxes.map((box) => Math.round(box.getBoundingClientRect().height)));
  assert.equal(new Set(heights).size, 1);
});

test('an image that fails to load is removed, leaving the placeholder', async () => {
  const broken = structuredClone(data);
  broken.items = [broken.items[0]];
  const v = await open({ structured: broken });
  // Dispatch the failure the browser would report for a 404 or a blocked host.
  await v.frame.locator('.card img').evaluate((img) => img.dispatchEvent(new Event('error')));
  assert.equal(await v.frame.locator('.card img').count(), 0);
  assert.equal(await v.frame.locator('.card .art').innerText(), 'No artwork');
});

test('excluded games with their reason, notes, caveats and coverage sit below the cards, collapsed', async () => {
  const v = await open();
  const sections = v.frame.locator('.extras details');
  assert.deepEqual(await lines(sections.locator('summary')), ['Filtered out (4)', 'Your notes (2)', 'Caveats (2)']);
  assert.deepEqual(await sections.evaluateAll((all) => all.map((details) => details.open)), [false, false, false]);

  await sections.nth(0).locator('summary').click();
  assert.deepEqual(await lines(sections.nth(0).getByRole('listitem')), [
    'Resident Evil 4 — You avoid horror games',
    'ELDEN RING — Costs 59.99 EUR, above your budget of 30.00 EUR',
    'Vampire Survivors — You marked it as not interested',
    'Stardew Valley — Recommended two weeks ago',
  ]);
  await sections.nth(1).locator('summary').press('Enter');
  assert.deepEqual(await lines(sections.nth(1).getByRole('listitem')), data.notes.map((note) => note.text));
  await sections.nth(2).locator('summary').press('Space');
  assert.deepEqual(await lines(sections.nth(2).getByRole('listitem')), data.caveats);

  assert.equal(await v.frame.locator('.extras > p').innerText(),
    'Based on your 120 most-played of 148 played games (93% of your playtime).', 'a sampled library is not called incomplete');
});

test('private library: empty state, caveats, and an honest coverage line', async () => {
  const v = await open({ structured: await sample('recommendations-private') });
  assert.equal(await v.frame.locator('.card').count(), 0);
  assert.match(await v.frame.locator('#app').innerText(), /0 games/);
  assert.match(await v.frame.locator('#app').innerText(), /Nothing to recommend right now/);
  assert.deepEqual(await lines(v.frame.locator('.extras summary')), ['Caveats (2)']);
  assert.equal(await v.frame.locator('.extras > p').innerText(), 'No play history was available, so results are not personalised.');
});

test('"Not interested" saves a memory through the host, dismisses the card, and tells the model', async () => {
  const v = await open({ tools: { save_memory: () => savedMemory() } });
  await card(v, 0).getByRole('button', { name: 'Not interested in Hades II' }).click();
  await card(v, 0).getByRole('button', { name: 'Undo not interested in Hades II' }).waitFor();

  assert.deepEqual((await v.sent('tools/call')).map((message) => message.params), [{
    name: 'save_memory',
    arguments: { text: 'Not interested (marked in the recommendations view)', rule: { type: 'game_feedback', game: '1145350', verdict: 'not_interested' } },
  }]);
  assert.equal(await card(v, 0).locator('.body').isVisible(), false);
  assert.equal(await card(v, 0).locator('.art').isVisible(), false);
  assert.deepEqual(await lines(card(v, 0).locator('.gone')), ['Hades II · Not interested, saved to your memories Undo']);
  assert.equal(await v.frame.locator('#live').innerText(), 'Hades II marked as not interested.');
  assert.equal(await v.frame.evaluate(() => document.activeElement.textContent), 'Undo', 'focus moves to the undo');
  assert.equal(await card(v, 1).locator('.body').isVisible(), true, 'other cards are untouched');

  await v.settle();
  assert.deepEqual((await v.sent('ui/update-model-context')).map((message) => message.params), [
    contextText('In the recommendations view the user marked these games as not interested (saved as memories): Steam app 1145350 ("Hades II").'),
  ]);
});

test('undo deletes the memory by the returned id and restores the card', async () => {
  const v = await open({ tools: { save_memory: () => savedMemory('m_abc123'), delete_memory: () => toolResult({ deleted: true }) } });
  await card(v, 0).getByRole('button', { name: 'Not interested in Hades II' }).click();
  await card(v, 0).getByRole('button', { name: 'Undo not interested in Hades II' }).click();
  await card(v, 0).getByRole('button', { name: 'Not interested in Hades II', exact: true }).waitFor();

  assert.deepEqual((await v.sent('tools/call')).at(-1).params, { name: 'delete_memory', arguments: { id: 'm_abc123' } });
  assert.equal(await card(v, 0).locator('.body').isVisible(), true);
  assert.equal(await card(v, 0).locator('.gone').isVisible(), false);
  assert.equal(await v.frame.locator('#live').innerText(), 'Hades II restored.');
  await v.settle();
  assert.deepEqual((await v.sent('ui/update-model-context')).at(-1).params,
    contextText('In the recommendations view the user has no games marked as not interested.'));
});

test('several dismissals are reported to the model together', async () => {
  const v = await open({ tools: { save_memory: () => savedMemory() } });
  await card(v, 0).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 2).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 2).getByRole('button', { name: /^Undo/ }).waitFor();
  await v.settle();
  assert.deepEqual((await v.sent('ui/update-model-context')).at(-1).params,
    contextText('In the recommendations view the user marked these games as not interested (saved as memories): Steam app 1145350 ("Hades II"), Steam app 753640 ("Outer Wilds").'));
});

test('a save that returns no id still dismisses the card, without offering an undo it cannot perform', async () => {
  const v = await open({ tools: { save_memory: () => ({ content: [{ type: 'text', text: 'Saved.' }] }) } });
  await card(v, 0).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 0).locator('.gone').waitFor();
  assert.equal(await card(v, 0).getByRole('button', { name: /^Undo/ }).count(), 0);
});

test('"Tell me more" sends a chat message asking for buy advice on that game', async () => {
  const v = await open();
  await card(v, 2).getByRole('button', { name: 'Tell me more about Outer Wilds' }).click();
  await v.settle();
  assert.deepEqual((await v.sent('ui/message')).map((message) => message.params), [{
    role: 'user', content: [{ type: 'text', text: 'Should I buy Steam app 753640 ("Outer Wilds")? Give me buy advice.' }],
  }]);
  assert.equal(await card(v, 2).locator('.msg').innerText(), '');
});

test('"Open in Steam" asks the host to open the store page', async () => {
  const v = await open();
  const link = card(v, 3).getByRole('link', { name: 'Open Deep Rock Galactic in Steam' });
  assert.equal(await link.getAttribute('href'), 'https://store.steampowered.com/app/548430');
  assert.equal(await link.getAttribute('rel'), 'noopener noreferrer');
  await link.click();
  await v.settle();
  assert.deepEqual((await v.sent('ui/open-link')).map((message) => message.params), [{ url: 'https://store.steampowered.com/app/548430' }]);
  assert.equal(v.page.context().pages().length, 1, 'the view itself opens nothing');
});

test('all actions work from the keyboard and show focus', async () => {
  const v = await open({ tools: { save_memory: () => savedMemory() } });
  await v.frame.locator('body').click({ position: { x: 1, y: 1 } });
  await v.page.keyboard.press('Tab');
  const focused = () => v.frame.evaluate(() => {
    const node = document.activeElement;
    const style = getComputedStyle(node);
    return { label: node.getAttribute('aria-label'), outline: `${style.outlineStyle} ${style.outlineWidth}` };
  });
  assert.deepEqual(await focused(), { label: 'Not interested in Hades II', outline: 'solid 2px' });
  await v.page.keyboard.press('Tab');
  assert.equal((await focused()).label, 'Tell me more about Hades II');
  await v.page.keyboard.press('Enter');
  await v.page.keyboard.press('Tab');
  assert.equal((await focused()).label, 'Open Hades II in Steam');
  await v.page.keyboard.press('Enter');
  await v.page.keyboard.press('Shift+Tab');
  await v.page.keyboard.press('Shift+Tab');
  await v.page.keyboard.press('Space');
  await card(v, 0).locator('.gone').waitFor();
  assert.deepEqual(v.events.map(([kind]) => kind).filter((kind) => kind.startsWith('ui/') || kind === 'tools/call').slice(0, 3),
    ['ui/message', 'ui/open-link', 'tools/call']);
});

test('host without server tools: no "Not interested", everything else works', async () => {
  const { serverTools, ...capabilities } = FULL_CAPABILITIES;
  const v = await open({ capabilities });
  assert.equal(await v.frame.getByRole('button', { name: /^Not interested/ }).count(), 0);
  assert.equal(await v.frame.getByRole('button', { name: /^Tell me more/ }).count(), 7);
  assert.equal((await v.sent('tools/call')).length, 0);
});

test('host without chat messages: no "Tell me more"', async () => {
  const { message, ...capabilities } = FULL_CAPABILITIES;
  const v = await open({ capabilities });
  assert.equal(await v.frame.getByRole('button', { name: /^Tell me more/ }).count(), 0);
  assert.equal(await v.frame.getByRole('button', { name: /^Not interested/ }).count(), 7);
});

test('host without ui/open-link: "Open in Steam" stays a plain, safe link', async () => {
  const { openLinks, ...capabilities } = FULL_CAPABILITIES;
  const v = await open({ capabilities });
  const link = card(v, 0).getByRole('link', { name: 'Open Hades II in Steam' });
  assert.equal(await link.getAttribute('href'), 'https://store.steampowered.com/app/1145350');
  assert.equal(await link.getAttribute('target'), '_blank');
  await link.click();
  await v.settle();
  assert.equal((await v.sent('ui/open-link')).length, 0);
});

test('host refuses tools/call: the card explains, and the action disappears everywhere', async () => {
  const v = await open({ tools: { save_memory: () => { throw new Error('Tool calls from apps are disabled'); } } });
  await card(v, 0).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 0).getByRole('alert').getByText('That did not work: Tool calls from apps are disabled').waitFor();
  assert.equal(await v.frame.getByRole('button', { name: /^Not interested/ }).count(), 0, 'hidden on every card');
  assert.equal(await card(v, 0).locator('.body').isVisible(), true, 'the card is not dismissed');
  assert.equal(await v.frame.getByRole('button', { name: /^Tell me more/ }).count(), 7, 'other actions stay');
  assert.equal((await v.sent('ui/update-model-context')).length, 0);
  assert.deepEqual(v.consoleErrors, []);
});

test('the server reports an error for the tool: the card explains, and the action stays', async () => {
  let attempts = 0;
  const v = await open({ tools: { save_memory: () => {
    attempts += 1;
    return attempts === 1 ? { isError: true, content: [{ type: 'text', text: 'You already have 500 memories.' }] } : savedMemory();
  } } });
  await card(v, 0).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 0).getByText('That did not work: You already have 500 memories.').waitFor();
  assert.equal(await card(v, 0).locator('.body').isVisible(), true);
  // Trying again succeeds and clears the message.
  await card(v, 0).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 0).locator('.gone').waitFor();
  assert.equal(await card(v, 0).locator('.msg').innerText(), '');
});

test('host refuses the undo: the card stays dismissed and says where to fix it', async () => {
  const v = await open({ tools: { save_memory: () => savedMemory(), delete_memory: () => { throw new Error('Denied by the user'); } } });
  await card(v, 0).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 0).getByRole('button', { name: /^Undo/ }).click();
  await card(v, 0).getByText('That did not work: Denied by the user You can still delete it from your memories.').waitFor();
  assert.equal(await card(v, 0).locator('.gone').isVisible(), true);
  assert.equal(await card(v, 0).getByRole('button', { name: /^Undo/ }).count(), 0);
});

test('host rejects ui/message, by error or by isError: explained, then hidden', async () => {
  for (const reject of [() => { throw new Error('Messages from apps are off'); }, () => ({ isError: true })]) {
    const v = await open({ on: { 'ui/message': reject } });
    await card(v, 1).getByRole('button', { name: /^Tell me more/ }).click();
    await card(v, 1).getByRole('alert').getByText(/That did not work: Messages from apps are off|The app declined the request\./).waitFor();
    assert.equal(await v.frame.getByRole('button', { name: /^Tell me more/ }).count(), 0);
    assert.equal(await v.frame.getByRole('button', { name: /^Not interested/ }).count(), 7);
    await v.close();
  }
});

test('host refuses ui/open-link: explained, and the link falls back to a plain link', async () => {
  const v = await open({ on: { 'ui/open-link': () => ({ isError: true }) } });
  const link = card(v, 0).getByRole('link', { name: 'Open Hades II in Steam' });
  await link.click();
  await card(v, 0).getByText('The app did not open the link.').waitFor();
  await link.click();
  await v.settle();
  assert.equal((await v.sent('ui/open-link')).length, 1, 'the host is not asked again');
  assert.equal(await link.isVisible(), true);
});

test('formats money, counts and hours in the viewer locale', async () => {
  const v = await open({ locale: 'de-DE' });
  assert.equal((await card(v, 0).locator('.price b').innerText()).replace(/\s/g, ' '), '23,99 €');
  assert.match(await card(v, 0).innerText(), /61\.204 reviews/);
  assert.match(await card(v, 0).innerText(), /Hades \(212,4 h\)/);
});

test('money without a usable currency code says so instead of showing the code', async () => {
  const odd = structuredClone(data);
  odd.items[0].game.price = { currency: 'EURO', initial_cents: 1999, final_cents: 1999, discount_percent: 0, discount_ends_at: null };
  odd.items[1].game.price = { currency: '', initial_cents: 500, final_cents: 500, discount_percent: 0, discount_ends_at: null };
  odd.items[3].game.price = { currency: 'XQZ', initial_cents: 700, final_cents: 700, discount_percent: 0, discount_ends_at: null };
  odd.items[2].game.price = { currency: 'JPY', initial_cents: 198000, final_cents: 198000, discount_percent: 0, discount_ends_at: null };
  const v = await open({ structured: odd });
  assert.equal(await card(v, 0).locator('.price').innerText(), '19.99 (currency unknown)');
  assert.equal(await card(v, 1).locator('.price').innerText(), '5.00 (currency unknown)');
  assert.equal(await card(v, 2).locator('.price').innerText(), '¥1,980', 'hundredths in every currency, as Steam reports them');
  assert.match(await card(v, 3).locator('.price').innerText(), /^XQZ\s7\.00$/, 'a well-formed code nobody uses is shown as it is');
});

test('the coverage line calls a sampled library sampled, and incomplete only when data could not be loaded', async () => {
  const line = async (coverage, degraded) => {
    const v = await open({ structured: { ...structuredClone(data), coverage, degraded } });
    const text = await v.frame.locator('.extras > p').innerText();
    await v.close();
    return text;
  };
  // The engine says which case it is: `sampled` for a sample taken by design, `complete: false` on a
  // degraded result for pages that could not be loaded. The view does not guess from the counts.
  const sample = { analysed: 150, total: 198, playtime_share: 0.92 };
  const sampled = { played_games: 198, games_with_metadata: 150, hours_covered: 0.92, complete: true, sampled: sample };
  assert.equal(await line(sampled, false), 'Based on your 150 most-played of 198 played games (92% of your playtime).');
  assert.equal(await line(sampled, true), 'Based on your 150 most-played of 198 played games (92% of your playtime).',
    'a gap elsewhere in the result is in the caveats, not here');
  const incomplete = { played_games: 198, games_with_metadata: 150, hours_covered: 0.92, complete: false };
  assert.equal(await line(incomplete, true), 'Based on 150 of 198 played games (92% of your playtime). Data for the rest could not be loaded.');
  assert.equal(await line({ ...incomplete, games_with_metadata: 140, hours_covered: 0.88, sampled: sample }, true),
    'Based on 140 of your 150 most-played games (88% of the playtime of all 198 played games). Data for the rest of those could not be loaded.');
  // Fewer games than played without the engine calling it a sample or a gap is neither.
  assert.equal(await line({ ...incomplete, complete: true }, false), 'Based on 150 of 198 played games (92% of your playtime).');
  assert.equal(await line({ played_games: 40, games_with_metadata: 40, hours_covered: 1, complete: true }, false),
    'Based on 40 of 40 played games (100% of your playtime).');
  assert.equal(await line({ played_games: 40, games_with_metadata: 40, hours_covered: 1, complete: true }, true),
    'Based on 40 of 40 played games (100% of your playtime).', 'a gap elsewhere in the result is in the caveats, not here');
  // A `sampled` that is not what the engine sends is ignored, not rendered.
  assert.equal(await line({ ...incomplete, complete: true, sampled: 'all' }, false), 'Based on 150 of 198 played games (92% of your playtime).');
  for (const text of [await line(sampled, false), await line(incomplete, true)]) assert.doesNotMatch(text, /again|cut short/i);
});

test('a new tool result replaces the old one and forgets dismissals', async () => {
  const v = await open({ tools: { save_memory: () => savedMemory() } });
  await card(v, 0).getByRole('button', { name: /^Not interested/ }).click();
  await card(v, 0).locator('.gone').waitFor();
  const next = structuredClone(data);
  next.items = next.items.slice(1, 3);
  await v.sendResult(toolResult(next));
  assert.deepEqual(await lines(v.frame.locator('.card h2')), CARDS.slice(1, 3));
  assert.equal(await v.frame.locator('.gone:visible').count(), 0);
});
