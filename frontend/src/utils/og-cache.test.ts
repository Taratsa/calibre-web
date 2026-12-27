import { expect, test } from 'bun:test';
import { cached } from './og-image';

test('concurrent misses share one render and a failure is not kept', async () => {
  let renders = 0;
  const slow = async () => {
    renders += 1;
    await Bun.sleep(10);
    if (renders === 1) throw new Error('boom');
    return Buffer.from('png');
  };
  const failed = await Promise.allSettled([cached('k', slow), cached('k', slow)]);
  expect(failed.map((result) => result.status)).toEqual(['rejected', 'rejected']);
  expect(renders).toBe(1);
  const images = await Promise.all([cached('k', slow), cached('k', slow)]);
  expect(images[0]).toBe(images[1]!);
  expect(await cached('k', slow)).toBe(images[0]!);
  expect(renders).toBe(2);
});
