import { closeSync, openSync, readSync } from 'node:fs';

/** Pixel size from a JPEG's frame header, reading only the segment headers before it. */
export function jpegSize(path: string): [number, number] | undefined {
  let fd: number | undefined;
  try {
    fd = openSync(path, 'r');
    const head = Buffer.alloc(9);
    if (readSync(fd, head, 0, 2, 0) !== 2 || head.readUInt16BE(0) !== 0xffd8) return undefined;
    for (let at = 2; readSync(fd, head, 0, 9, at) === 9 && head[0] === 0xff; ) {
      const marker = head[1]!;
      if (marker === 0xff) {
        at += 1;
        continue;
      }
      // SOF0..SOF15, minus DHT (c4), JPG (c8) and DAC (cc).
      if (marker >= 0xc0 && marker <= 0xcf && marker !== 0xc4 && marker !== 0xc8 && marker !== 0xcc) {
        const height = head.readUInt16BE(5);
        const width = head.readUInt16BE(7);
        return width && height ? [width, height] : undefined;
      }
      at += 2 + head.readUInt16BE(2);
    }
    return undefined;
  } catch {
    return undefined;
  } finally {
    if (fd !== undefined) closeSync(fd);
  }
}
