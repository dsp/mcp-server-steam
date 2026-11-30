// The views' sanitize() is a port of `sanitize` in src/render.rs. sanitize-vectors.json holds the two
// to each other: the Rust test `the_shared_vectors_hold` reads the same file. The function runs here in
// the browser, because its character classes come from the engine's Unicode tables.
import assert from 'node:assert/strict';
import { after, before, test } from 'node:test';
import { readFile } from 'node:fs/promises';
import { sample, startHarness, VIEWS } from './harness.mjs';

const { vectors } = JSON.parse(await readFile(new URL('sanitize-vectors.json', import.meta.url), 'utf8'));

let harness;
before(async () => { harness = await startHarness(); });
after(() => harness.close());

for (const view of VIEWS) {
  test(`${view}: sanitize reproduces every shared vector`, async () => {
    assert.ok(vectors.length >= 50, 'the vector file is the one both implementations are held to');
    const v = await harness.openView({ view, structured: await sample(view) });
    const outputs = await v.frame.evaluate((cases) => cases.map(({ input, max }) => sanitize(input, max)), vectors);
    vectors.forEach(({ input, max, output }, i) => {
      assert.equal(outputs[i], output, `sanitize(${JSON.stringify(input)}, ${max})`);
    });
    await v.close();
  });
}

// The invariant the views rely on when they put untrusted text between double quotes or on a line of
// their own text: whatever goes in, no quotation mark, line break or invisible character comes out.
test('sanitised text holds nothing that could end a quoted value or start a line', async () => {
  const v = await harness.openView({ view: 'recommendations', structured: await sample('recommendations') });
  const problems = await v.frame.evaluate(() => {
    const alphabet = ['a', 'B', ' ', '  ', '\n', '\r\n', '\t', '"', '“', '”', '„', '«', '»', '″', '＂',
      '〝', '❝', "'", '#', '# ', '[', '［', 'memory', 'MEMORY ', ']', '·', ' · ', '•', '​', '‍',
      '‌', '️', '‮', '⁦', '­', '﻿', '\u0000', '\u001B', '\u0085', ' ', ' ', '　',
      'م', 'ی', '\u{1F468}', '\u{1F469}', '❤', '\u{E0041}', '', '\uD83D', '\uDC68', '.', '\\', '`', '…'];
    let seed = 0x2545F491;
    const next = (n) => { seed = (Math.imul(seed, 1664525) + 1013904223) >>> 0; return seed % n; };
    const bad = /["\p{Pi}\p{Pf}\p{Cc}\p{Zl}\p{Zp}­​‎‏‪-‮⁠-⁯﻿-\uD800-\uDFFF]/u;
    const found = [];
    for (let round = 0; round < 20000 && found.length < 5; round += 1) {
      const input = Array.from({ length: 1 + next(24) }, () => alphabet[next(alphabet.length)]).join('');
      const max = 1 + next(60);
      const output = sanitize(input, max);
      const why = bad.test(output) ? 'a forbidden character'
        : Array.from(output).length > max + 1 ? 'too long'
          : /^\s|\s$|\s\s/u.test(output) ? 'stray whitespace'
            : /^#+( |$)/.test(output) ? 'a heading marker'
              : /(^| )·|·( |$)/.test(output) ? 'a field separator'
                : /\[ *memory/i.test(output) ? 'a memory tag' : '';
      if (why) found.push({ why, input: JSON.stringify(input), output: JSON.stringify(output) });
    }
    return found;
  });
  assert.deepEqual(problems, []);
  await v.close();
});
