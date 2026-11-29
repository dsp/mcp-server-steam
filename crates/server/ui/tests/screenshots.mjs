// Renders every view with its samples, in light and dark, wide and narrow, for a visual check.
// Usage: node screenshots.mjs [output directory]
import { mkdir } from 'node:fs/promises';
import { join, resolve } from 'node:path';
import { startHarness, sample, toolResult } from './harness.mjs';

const out = resolve(process.argv[2] ?? 'shots');
await mkdir(out, { recursive: true });

const shots = [
  { view: 'recommendations', data: 'recommendations', width: 900 },
  { view: 'recommendations', data: 'recommendations', width: 360, name: 'recommendations-narrow' },
  { view: 'recommendations', data: 'recommendations-private', width: 900, name: 'recommendations-private' },
  { view: 'buy-advice', data: 'buy-advice', width: 1180 },
  { view: 'buy-advice', data: 'buy-advice', width: 360, name: 'buy-advice-narrow' },
  { view: 'buy-advice', data: 'buy-advice-edge', width: 1180, name: 'buy-advice-edge' },
  { view: 'memories', data: 'memories', width: 760 },
  { view: 'memories', data: 'memories', width: 360, name: 'memories-narrow' },
  { view: 'memories', data: 'memories-empty', width: 760, name: 'memories-empty' },
  // Interaction states: a dismissed card, an open editor and a delete confirmation.
  { view: 'recommendations', data: 'recommendations', width: 900, name: 'recommendations-dismissed',
    act: (frame) => frame.locator('.card').nth(1).locator('.dismiss').click() },
  { view: 'memories', data: 'memories', width: 760, name: 'memories-editing', async act(frame) {
    await frame.locator('.mem').nth(4).getByRole('button', { name: 'Edit' }).click();
    await frame.locator('.mem').nth(1).getByRole('button', { name: 'Delete' }).click();
  } },
];
const tools = { save_memory: () => toolResult({ memory: { id: 'm_shot01' }, replaced: null }) };

const harness = await startHarness();
try {
  for (const shot of shots) {
    for (const theme of ['light', 'dark']) {
      const view = await harness.openView({
        view: shot.view, structured: await sample(shot.data), width: shot.width, colorScheme: theme,
        hostContext: { theme }, scale: 2, tools, now: '2026-11-29T12:00:00Z',
      });
      await shot.act?.(view.frame);
      await view.settle(400);
      const file = join(out, `${shot.name ?? shot.view}-${theme}.png`);
      await view.page.screenshot({ path: file, fullPage: true });
      console.log(file);
      await view.close();
    }
  }
} finally {
  await harness.close();
}
