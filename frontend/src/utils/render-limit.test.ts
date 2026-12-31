import { expect, test } from 'bun:test';
import { renderLimit } from './render-limit';
import { setImmediate } from 'node:timers/promises';

const empty = async () => new Response(null, { status: 204 });

test('busy through the last chunk, then reusable after success, failure or empty response', async () => {
  const render = renderLimit(1);
  const signal = new AbortController().signal;
  const first = await render(signal, async () => new Response('book'));
  const busy = await render(signal, empty);
  expect(busy.status).toBe(503);
  expect(busy.headers.get('Retry-After')).toBe('2');
  expect(busy.headers.get('Cache-Control')).toBe('no-store');
  expect(await first.text()).toBe('book');
  await setImmediate();
  expect((await render(signal, empty)).status).toBe(204);
  await expect(render(signal, async () => { throw new Error('failed'); })).rejects.toThrow('failed');
  expect((await render(signal, empty)).status).toBe(204);
});

test('disconnect cancels the source and frees its slot', async () => {
  const render = renderLimit(1);
  const client = new AbortController();
  const cancelled = Promise.withResolvers<void>();
  const source = new ReadableStream({ cancel: () => cancelled.resolve() });
  await render(client.signal, async () => new Response(source));
  client.abort();
  await cancelled.promise;
  await setImmediate();
  expect((await render(new AbortController().signal, empty)).status).toBe(204);
});
