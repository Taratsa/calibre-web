import { describe, expect, test } from 'bun:test';
import { coverSrcset } from './cover-srcset';

describe('coverSrcset', () => {
  test('uses the widths the backend produces for the cover aspect', () => {
    expect(coverSrcset('/cover_thumb/1', 'v=2', [1500, 1000])).toBe(
      '/cover_thumb/1/sm?v=2 382w, /cover_thumb/1/md?v=2 766w, /cover_thumb/1/lg?v=2 1500w',
    );
    expect(coverSrcset('/cover_thumb/1', '')).toBe(
      '/cover_thumb/1/sm 170w, /cover_thumb/1/md 340w, /cover_thumb/1/lg 680w',
    );
  });

  test('lists a small original once', () => {
    expect(coverSrcset('/cover_thumb/1', '', [150, 200])).toBe('/cover_thumb/1/sm 150w');
  });
});
