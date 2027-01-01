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

test('queued requests take freed slots in order; overflow, timeout and disconnect are refused', async () => {
  const render = renderLimit(1, { queue: 2, waitMs: 1000 });
  const signal = new AbortController().signal;
  const gate = Promise.withResolvers<Response>();
  const order: number[] = [];
  const run = (id: number) => async () => {
    order.push(id);
    return new Response(null, { status: 204 });
  };
  const first = render(signal, () => gate.promise);
  const leaver = new AbortController();
  const left = render(leaver.signal, run(1));
  const second = render(signal, run(2));
  expect((await render(signal, run(3))).status).toBe(503);
  leaver.abort();
  expect((await left).status).toBe(503);
  const third = render(signal, run(4));
  gate.resolve(new Response(null, { status: 204 }));
  await first;
  expect((await second).status).toBe(204);
  expect((await third).status).toBe(204);
  expect(order).toEqual([2, 4]);
});

test('a request that waits too long is refused and does not leak the slot', async () => {
  const render = renderLimit(1, { queue: 1, waitMs: 5 });
  const signal = new AbortController().signal;
  const gate = Promise.withResolvers<Response>();
  const first = render(signal, () => gate.promise);
  expect((await render(signal, empty)).status).toBe(503);
  gate.resolve(new Response(null, { status: 204 }));
  await first;
  expect((await render(signal, empty)).status).toBe(204);
});
