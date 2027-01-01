import { expect, test } from 'bun:test';
import { mkdtemp, rm, writeFile } from 'node:fs/promises';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { jsonCache } from './memorial';

const save = async (file: string, value: unknown) =>
  writeFile(file, Bun.zstdCompressSync(Buffer.from(JSON.stringify(value))));

test('shares one parse, reloads a changed file, evicts the oldest and forgets failures', async () => {
  const dir = await mkdtemp(join(tmpdir(), 'memorial-'));
  try {
    const [a, b] = [join(dir, 'a'), join(dir, 'b')];
    await save(a, ['first']);
    await save(b, ['other']);
    const load = jsonCache(12);

    const [one, two] = await Promise.all([load<string[]>(a), load<string[]>(a)]);
    expect(two).toBe(one);
    expect(await load<string[]>(a)).toBe(one);

    await save(a, ['changed']);
    const changed = await load<string[]>(a);
    expect(changed).toEqual(['changed']);

    await load(b); // 11 + 9 bytes exceed the budget of 12: `a` goes.
    const again = await load<string[]>(a);
    expect(again).toEqual(changed);
    expect(again).not.toBe(changed);

    await writeFile(b, 'not zstd');
    await expect(load(b)).rejects.toThrow();
    await save(b, ['fixed']);
    expect(await load<string[]>(b)).toEqual(['fixed']);
  } finally {
    await rm(dir, { recursive: true });
  }
});
