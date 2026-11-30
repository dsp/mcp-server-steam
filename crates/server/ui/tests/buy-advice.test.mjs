// buy-advice.html: rendering of { advice: BuyAdvice[] }.
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { sample, startHarness } from './harness.mjs';

const view = 'buy-advice';
const lines = async (locator) => (await locator.allInnerTexts()).map((text) => text.replace(/\s+/g, ' ').trim());
const one = async (locator) => (await lines(locator))[0];

let harness;
let data;
let edge;
before(async () => { harness = await startHarness(); data = await sample('buy-advice'); edge = await sample('buy-advice-edge'); });
after(() => harness.close());

const open = (options = {}) => harness.openView({ view, structured: data, width: 1180, ...options });
const game = (v, index) => v.frame.locator('.game').nth(index);
const section = (v, index, title) => game(v, index).locator('section').filter({ has: v.frame.getByRole('heading', { name: title, exact: true, level: 3 }) });
const facts = async (v, index, title) => {
  const terms = await lines(section(v, index, title).locator('dt'));
  const values = await lines(section(v, index, title).locator('dd'));
  return Object.fromEntries(terms.map((term, i) => [term, values[i]]));
};

test('every verdict has its own plain label, its own colour, and the confidence', async () => {
  const all = { advice: [...data.advice, ...edge.advice] };
  const v = await open({ structured: all });
  assert.deepEqual(await lines(v.frame.locator('.verdict')), [
    'Verdict: Buy now High confidence',
    'Verdict: Wait for a sale Medium confidence',
    'Verdict: Skip it High confidence',
    'Verdict: Free to play High confidence',
    'Verdict: Not released yet Low confidence',
    'Verdict: Already owned High confidence',
    'Verdict: Worth considering Low confidence',
  ]);
  for (const colorScheme of ['light', 'dark']) {
    const themed = await open({ structured: all, colorScheme });
    const colours = await themed.frame.locator('.verdict').evaluateAll((banners) => banners.map((banner) => {
      const label = banner.querySelector('b');
      return [getComputedStyle(label).color, getComputedStyle(banner).backgroundColor, getComputedStyle(banner).borderLeftColor];
    }));
    assert.equal(new Set(colours.map(([text]) => text)).size, 7, `${colorScheme}: seven distinct label colours`);
    assert.equal(new Set(colours.map(([, background]) => background)).size, 7, `${colorScheme}: seven distinct backgrounds`);
    for (const [text, , border] of colours) assert.equal(border, text);
    await themed.close();
  }
});

test('verdict colours keep readable contrast in both themes', async () => {
  const luminance = (rgb) => {
    const [r, g, b] = rgb.match(/[\d.]+/g).slice(0, 3).map((channel) => channel / 255).map((c) => (c <= 0.03928 ? c / 12.92 : ((c + 0.055) / 1.055) ** 2.4));
    return 0.2126 * r + 0.7152 * g + 0.0722 * b;
  };
  const contrast = (a, b) => (Math.max(luminance(a), luminance(b)) + 0.05) / (Math.min(luminance(a), luminance(b)) + 0.05);
  for (const colorScheme of ['light', 'dark']) {
    const v = await open({ structured: { advice: [...data.advice, ...edge.advice] }, colorScheme });
    const pairs = await v.frame.locator('.verdict').evaluateAll((banners) => banners.map((banner) => [
      banner.querySelector('b').textContent, getComputedStyle(banner.querySelector('b')).color, getComputedStyle(banner).backgroundColor,
      getComputedStyle(banner.querySelector('.small')).color,
    ]));
    for (const [label, text, background, detail] of pairs) {
      assert.ok(contrast(text, background) >= 4.5, `${colorScheme} "${label}": ${contrast(text, background).toFixed(2)}`);
      assert.ok(contrast(detail, background) >= 4.5, `${colorScheme} "${label}" confidence: ${contrast(detail, background).toFixed(2)}`);
    }
    await v.close();
  }
});

test('header: name, release state and the Steam link', async () => {
  const v = await open();
  assert.deepEqual(await lines(v.frame.locator('.game h2')), ['Hades II', 'ELDEN RING', 'Resident Evil 4']);
  assert.equal(await one(game(v, 0).locator('.top p')), 'Released Sep 25, 2025 · On wishlist');
  assert.equal(await game(v, 0).locator('.top time').getAttribute('datetime'), '2025-09-25');
  assert.equal(await v.frame.getByRole('heading', { level: 1 }).innerText(), 'Buy advice');

  await game(v, 1).getByRole('link', { name: 'Open ELDEN RING in Steam' }).click();
  await v.settle();
  assert.deepEqual((await v.sent('ui/open-link')).map((message) => message.params), [{ url: 'https://store.steampowered.com/app/1245620' }]);
});

test('price block: current, regular, discount, lows, offer end and the estimated next sale', async () => {
  const v = await open();
  assert.equal(await one(game(v, 0).locator('.price')), '−20% regular price €29.99 now €23.99');
  assert.deepEqual(await facts(v, 0, 'Price'), {
    'Offer ends': 'Dec 3, 2026',
    'Lowest on Steam': '€23.99 · −20% · Nov 27, 2026',
    'Lowest anywhere': '€22.49 · −25% at Fanatical · Oct 16, 2026',
    'Next big sale': 'Steam Winter Sale · around Dec 17, 2026 (in 18 days) Estimate',
  });
  assert.equal(await section(v, 0, 'Price').locator('.chip').innerText(), 'Estimate', 'the sale date is flagged as an estimate');

  assert.equal(await one(game(v, 1).locator('.price')), '€59.99');
  assert.deepEqual(await facts(v, 1, 'Price'), {
    'Lowest on Steam': '€35.99 · −40% · Jun 26, 2026',
    'Lowest anywhere': '€31.19 · −48% at GreenManGaming · Jun 21, 2026',
    'Cheaper right now': '€49.79 · −17% at Gamesplanet',
    'Next big sale': 'Steam Winter Sale · around Dec 17, 2026 (in 18 days) Estimate',
  });
  // Steam low and all-time low are the same record: shown once.
  assert.deepEqual(Object.keys(await facts(v, 2, 'Price')), ['Offer ends', 'Lowest on Steam', 'Next big sale']);
});

test('the bar shows how far the current price is from the historic low', async () => {
  const v = await open();
  const bar = async (index) => {
    const box = section(v, index, 'Price');
    return {
      label: await box.getByRole('img').getAttribute('aria-label'),
      position: await box.locator('.bar .dot').evaluate((dot) => dot.style.left),
      ends: await lines(box.locator('.ends span')),
      caption: await one(box.locator('.ends + p')),
    };
  };
  assert.deepEqual(await bar(0), {
    label: 'Now €23.99. At the lowest price on Steam.', position: '0%',
    ends: ['Lowest €23.99', 'Regular €29.99'], caption: 'At the lowest price on Steam',
  });
  assert.deepEqual(await bar(1), {
    label: 'Now €59.99. €24.00 above the lowest price on Steam.', position: '100%',
    ends: ['Lowest €35.99', 'Regular €59.99'], caption: '€24.00 above the lowest price on Steam',
  });
  const third = await bar(2);
  assert.equal(third.caption, '€4.00 above the lowest price on Steam');
  assert.equal(Math.round(parseFloat(third.position) * 10) / 10, 16.7, '4.00 of the 24.00 between low and regular');
  // The marker really sits where the number says.
  const geometry = await section(v, 2, 'Price').locator('.bar').evaluate((track) => {
    const dot = track.querySelector('.dot').getBoundingClientRect();
    const box = track.getBoundingClientRect();
    return (dot.left + dot.width / 2 - box.left) / box.width;
  });
  assert.ok(Math.abs(geometry - 1 / 6) < 0.01);
});

test('a new low, another currency, or no discount history: no misleading bar', async () => {
  const odd = structuredClone(data);
  odd.advice[0].price_history.steam_low.cents = 2599; // current price beats the recorded low
  odd.advice[1].price_history.steam_low.currency = 'USD'; // not comparable
  odd.advice[2].price_history = { steam_low: null, all_time_low: { currency: 'EUR', cents: 1799, discount_percent: 55, at: null, shop: 'Fanatical' }, best_current_elsewhere: null };
  const v = await open({ structured: odd });
  assert.equal(await one(section(v, 0, 'Price').locator('.ends + p')), '€2.00 below the previous lowest price on Steam');
  assert.equal(await section(v, 0, 'Price').locator('.bar .dot').evaluate((dot) => dot.style.left), '0%');
  assert.equal(await section(v, 1, 'Price').locator('.bar').count(), 0);
  assert.equal((await facts(v, 1, 'Price'))['Lowest on Steam'], '$35.99 · −40% · Jun 26, 2026');
  assert.equal(await one(section(v, 2, 'Price').locator('.ends + p')), '€2.00 above the lowest price on record');
  assert.deepEqual(Object.keys(await facts(v, 2, 'Price')), ['Offer ends', 'Lowest anywhere', 'Next big sale']);
});

test('review bar with share, count and Steam label', async () => {
  const v = await open();
  const reviews = section(v, 0, 'Reviews');
  assert.equal(await reviews.getByRole('img').getAttribute('aria-label'), '94% positive');
  assert.equal(await reviews.locator('.meter span').evaluate((fill) => fill.style.width), '94%');
  assert.equal(await one(reviews.locator('p')), '94% positive · 61,204 reviews · Very Positive');

  const mixed = structuredClone(data);
  mixed.advice[0].game.review_percent = 55;
  mixed.advice[1].game.review_percent = 20;
  const w = await open({ structured: mixed });
  const fills = await w.frame.locator('section .meter[role=img] span').evaluateAll((spans) => spans.map((span) => getComputedStyle(span).backgroundColor));
  assert.equal(new Set(fills).size, 3, 'mixed, negative and positive reviews are tinted differently (the text carries the number)');
});

test('taste match: score, liked and disliked traits, similar played games and backlog', async () => {
  const v = await open();
  assert.equal(await one(section(v, 0, 'Taste match').locator('p').first()), '93 out of 100');
  assert.equal(await section(v, 0, 'Taste match').locator('.meter span').evaluate((fill) => fill.style.width), '93%');
  assert.deepEqual(await facts(v, 0, 'Taste match'), {
    'You like': 'Action Roguelike Hack and Slash Mythology',
    'You played': 'Hades (212.4 h), Dead Cells (64.1 h)',
    'In your backlog': 'Returnal (1.2 h)',
  });
  assert.deepEqual(await facts(v, 2, 'Taste match'), { 'You like': 'Action', 'You avoid': 'Horror Survival Horror' });
});

test('factors are grouped For / Against / Neutral, in order, with one to three dots for weight', async () => {
  const v = await open();
  const groups = section(v, 0, 'Why').locator('.group');
  assert.deepEqual(await lines(groups.locator('h4')), ['For', 'Against', 'Neutral']);
  const rows = async (index) => {
    const items = groups.nth(index).getByRole('listitem');
    const out = [];
    for (let i = 0; i < await items.count(); i += 1) {
      out.push([
        await items.nth(i).getByRole('img').getAttribute('aria-label'),
        await items.nth(i).locator('.dots .on').count(),
        await one(items.nth(i).locator('span').last()),
      ]);
    }
    return out;
  };
  assert.deepEqual(await rows(0), [
    ['Weight 3 of 3', 3, 'Strong match: you played Hades for 212.4 hours and Dead Cells for 64.1 hours.'],
    ['Weight 2 of 3', 2, 'The current price equals the lowest price recorded on Steam.'],
    ['Weight 2 of 3', 2, '94% of 61,204 reviews are positive.'],
    ['Weight 1 of 3', 1, 'You said you love roguelikes.'],
  ]);
  assert.deepEqual(await rows(1), [['Weight 1 of 3', 1, 'You own one similar game you have barely played (Returnal).']]);
  assert.equal((await rows(2))[0][1], 1);
  assert.equal(await section(v, 0, 'Why').locator('.dots i').count(), 18, 'always three dots, filled or hollow');
  // Resident Evil 4 has no neutral factors: the empty group is left out.
  assert.deepEqual(await lines(section(v, 2, 'Why').locator('h4')), ['For', 'Against']);
});

test('out-of-range weights and unknown directions do not break the factor list', async () => {
  const odd = structuredClone(data);
  odd.advice[0].factors = [
    { signal: 'price', direction: 'for', weight: 9, detail: 'Too heavy.' },
    { signal: 'price', direction: 'sideways', weight: 0, detail: 'Unknown direction.' },
  ];
  const v = await open({ structured: odd });
  assert.deepEqual(await lines(section(v, 0, 'Why').locator('h4')), ['For', 'Neutral']);
  assert.deepEqual(await section(v, 0, 'Why').getByRole('img').evaluateAll((dots) => dots.map((dot) => dot.getAttribute('aria-label'))), ['Weight 3 of 3', 'Weight 1 of 3']);
});

test('notes and missing data', async () => {
  const v = await open();
  assert.deepEqual(await lines(section(v, 0, 'Your notes').getByRole('listitem')), ['Trying to finish what I already own before buying more.']);
  assert.equal(await section(v, 1, 'Your notes').count(), 0);
  assert.equal(await section(v, 0, 'Missing data').count(), 0);

  const w = await open({ structured: edge });
  assert.deepEqual(await lines(section(w, 1, 'Missing data').getByRole('listitem')), ['Price', 'Reviews', 'Price history']);
});

test('edge cases: free, unreleased, owned, and a game with every optional field absent', async () => {
  const v = await open({ structured: edge });
  assert.deepEqual(await lines(v.frame.locator('.game h2')), ['Warframe', 'Lanternfall', 'Hades', 'Untitled Prototype']);

  // Free: nothing to compare, no taste section because the library is private.
  assert.equal(await one(game(v, 0).locator('.price')), 'Free');
  assert.equal(await section(v, 0, 'Price').locator('.bar, dl').count(), 0);
  assert.equal(await section(v, 0, 'Taste match').count(), 0);

  // Not released: no price, no reviews, no artwork.
  assert.equal(await one(game(v, 1).locator('.top p')), 'Coming soon · On wishlist');
  assert.equal(await one(game(v, 1).locator('.price')), 'Not priced yet');
  assert.equal(await one(section(v, 1, 'Reviews').locator('p')), 'No reviews yet');
  assert.equal(await game(v, 1).locator('img').count(), 0);
  assert.equal(await game(v, 1).locator('.art').innerText(), 'No artwork');

  // Owned, priced in another currency, with a low that has no date.
  assert.equal(await one(game(v, 2).locator('.top p')), 'Released Sep 17, 2020 · Owned · 212.4 h played');
  assert.equal(await one(game(v, 2).locator('.price')), '$24.99');
  assert.deepEqual(await facts(v, 2, 'Price'), { 'Lowest on Steam': '$9.99 · −60%' });
  assert.equal(await one(section(v, 2, 'Price').locator('.ends + p')), '$15.00 above the lowest price on Steam');

  // Minimal: the sections that have nothing to say are absent.
  assert.equal(await game(v, 3).locator('.top p').count(), 0);
  assert.equal(await one(game(v, 3).locator('.price')), 'No price listed');
  assert.equal(await section(v, 3, 'Why').count(), 0);
  assert.equal(await section(v, 3, 'Taste match').count(), 0);
  assert.equal(await section(v, 3, 'Your notes').count(), 0);
  assert.equal(await section(v, 3, 'Missing data').getByRole('listitem').count(), 4);
  assert.deepEqual(v.consoleErrors, []);
});

test('several games sit side by side on a wide screen and stack on a narrow one', async () => {
  const wide = await open({ width: 1180 });
  const boxes = await wide.frame.locator('.game').evaluateAll((cards) => cards.map((card) => { const r = card.getBoundingClientRect(); return [Math.round(r.left), Math.round(r.top)]; }));
  assert.equal(new Set(boxes.map(([, top]) => top)).size, 1, 'one row');
  assert.equal(new Set(boxes.map(([left]) => left)).size, 3, 'three columns');

  const narrow = await open({ width: 392 });
  const stacked = await narrow.frame.locator('.game').evaluateAll((cards) => cards.map((card) => { const r = card.getBoundingClientRect(); return [Math.round(r.left), Math.round(r.top)]; }));
  assert.equal(new Set(stacked.map(([left]) => left)).size, 1, 'one column');
  assert.equal(new Set(stacked.map(([, top]) => top)).size, 3);
  assert.ok(await narrow.fitsWidth());
});

test('a single game does not stretch across a wide screen', async () => {
  const v = await open({ structured: { advice: [data.advice[0]] }, width: 1180 });
  const width = await v.frame.locator('.game').evaluate((card) => card.getBoundingClientRect().width);
  assert.ok(width <= 600, `card is ${width}px wide`);
});

test('an empty advice list says so', async () => {
  const v = await open({ structured: { advice: [] } });
  assert.match(await v.frame.locator('#app').innerText(), /No advice to show/);
});

test('the view only reads: it never calls a server tool, sends a message or updates model context', async () => {
  const v = await open();
  for (const link of await v.frame.getByRole('link').all()) await link.click();
  await v.settle();
  assert.equal((await v.sent('tools/call')).length, 0);
  assert.equal((await v.sent('ui/message')).length, 0);
  assert.equal((await v.sent('ui/update-model-context')).length, 0);
  assert.equal((await v.sent('ui/open-link')).length, 3);
});

test('host refuses ui/open-link: the card says so and the link stays a plain link', async () => {
  const v = await open({ on: { 'ui/open-link': () => { throw new Error('Links are disabled'); } } });
  await game(v, 0).getByRole('link').click();
  await game(v, 0).getByRole('alert').getByText('The app did not open the link.').waitFor();
  assert.equal(await game(v, 0).getByRole('link').getAttribute('href'), 'https://store.steampowered.com/app/1145350');
});

test('dates follow the viewer locale', async () => {
  const v = await open({ locale: 'de-DE' });
  assert.equal(await one(game(v, 0).locator('.top p')), 'Released 25. Sept. 2025 · On wishlist');
  assert.equal((await facts(v, 0, 'Price'))['Offer ends'], '3. Dez. 2026');
  assert.equal((await one(game(v, 0).locator('.price b'))).replace(/\s/g, ' '), '23,99 €');
});
