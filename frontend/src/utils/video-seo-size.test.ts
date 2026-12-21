import { describe, expect, test } from 'bun:test';
import { thumbnailSize } from './video-seo';

describe('thumbnailSize', () => {
  test('a YouTube hqdefault thumbnail is 480x360', () => {
    expect(thumbnailSize({ thumbnail: 'https://i.ytimg.com/vi/CPpVu28RIxg/hqdefault.jpg' })).toEqual({ width: 480, height: 360 });
  });

  test('a thumbnail of unknown size declares none, rather than the 1200x630 card size', () => {
    expect(thumbnailSize({ thumbnail: 'https://archive.org/services/img/some-item' })).toBeNull();
    expect(thumbnailSize({ thumbnail: 'https://i.ytimg.com/vi/abc/maxresdefault.jpg' })).toBeNull();
    expect(thumbnailSize({ thumbnail: null })).toBeNull();
  });
});
