import { describe, expect, test } from 'bun:test';
import { coverVersion, ogImageVersion } from './cover-version';

const modified = '2026-12-18 19:46:10.423807+00:00';
const seconds = Math.floor(new Date(modified).getTime() / 1000);

describe('ogImageVersion', () => {
  test('an untouched book keeps the URL it always had', () => {
    const book = { cover_url: `/cover_thumb/1?v=${seconds}`, last_modified: modified, timestamp: modified };
    expect(ogImageVersion(book)).toBe(encodeURIComponent(modified));
  });

  test('a cover rewritten after the row changes the URL', () => {
    const book = { cover_url: `/cover_thumb/1?v=${seconds + 200_000}`, last_modified: modified, timestamp: modified };
    expect(ogImageVersion(book)).toBe(`${encodeURIComponent(modified)}&c=${seconds + 200_000}`);
  });

  test('a cover URL without a version leaves the URL alone', () => {
    expect(coverVersion({ cover_url: '/cover_thumb/1' })).toBeNull();
    const book = { cover_url: '/cover_thumb/1', last_modified: modified, timestamp: null };
    expect(ogImageVersion(book)).toBe(encodeURIComponent(modified));
  });
});
