import { expect, test } from 'bun:test';
import { mkdtempSync, rmSync, writeFileSync } from 'node:fs';
import { tmpdir } from 'node:os';
import { join } from 'node:path';
import { jpegSize } from './jpeg-size';

test('reads the frame size past a large metadata segment', () => {
  const dir = mkdtempSync(join(tmpdir(), 'jpeg-size-'));
  try {
    const app1 = Buffer.alloc(60_004);
    app1.set([0xff, 0xe1, 0xea, 0x62]);
    const frame = Buffer.from([0xff, 0xc2, 0, 17, 8, 0x03, 0xe8, 0x02, 0x9a, 3, 0, 0]);
    const path = join(dir, 'cover.jpg');
    writeFileSync(path, Buffer.concat([Buffer.from([0xff, 0xd8]), app1, frame]));
    expect(jpegSize(path)).toEqual([666, 1000]);
    writeFileSync(path, 'not a jpeg');
    expect(jpegSize(path)).toBeUndefined();
    expect(jpegSize(join(dir, 'missing.jpg'))).toBeUndefined();
  } finally {
    rmSync(dir, { recursive: true, force: true });
  }
});
