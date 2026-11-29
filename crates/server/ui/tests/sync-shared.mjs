// Copies the shared CSS and JS blocks from recommendations.html into the other views.
//
// The views have no build step: each file is complete as committed, and the shared blocks are
// duplicated on purpose. Edit them in recommendations.html, run `npm run sync`, commit all three.
// static.test.mjs fails when the copies differ.
import { readFile, writeFile } from 'node:fs/promises';

export const SOURCE = 'recommendations.html';

/** Shared blocks as [begin marker, end marker, files that carry a copy]. */
export const BLOCKS = [
  // Theme tokens and base styles; the postMessage bridge, DOM builder, formatters and view lifecycle.
  ['/* shared:css begin', '/* shared:css end */', ['buy-advice.html', 'memories.html']],
  ['// shared:js begin', '// shared:js end', ['buy-advice.html', 'memories.html']],
  // Artwork, price and link helpers, only in the views that show games.
  ['/* shared:game-css begin', '/* shared:game-css end */', ['buy-advice.html']],
  ['// shared:game-js begin', '// shared:game-js end', ['buy-advice.html']],
];

/** The text of one shared block, markers included. */
export function block(html, begin, end) {
  const from = html.indexOf(begin);
  const to = html.indexOf(end);
  if (from < 0 || to < from) throw new Error(`missing block ${begin}`);
  return html.slice(from, to + end.length);
}

if (import.meta.url === `file://${process.argv[1]}`) {
  const dir = new URL('../', import.meta.url);
  const source = await readFile(new URL(SOURCE, dir), 'utf8');
  const files = new Map();
  for (const [begin, end, copies] of BLOCKS) {
    for (const file of copies) {
      const html = files.get(file) ?? await readFile(new URL(file, dir), 'utf8');
      files.set(file, html.replace(block(html, begin, end), () => block(source, begin, end)));
    }
  }
  for (const [file, html] of files) {
    await writeFile(new URL(file, dir), html);
    console.log(`synced ${file}`);
  }
}
