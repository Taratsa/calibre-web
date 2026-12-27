/** Width descriptors for `/cover_thumb/<id>/<sm|md|lg>`: the backend scales `cover.jpg` to these heights. */
const VARIANTS = [
  ['sm', 255],
  ['md', 510],
  ['lg', 1020],
] as const;

/** Mirrors `write_thumbnail` (rust/backend/src/thumbnail_job.rs): even width, never enlarged. */
function variantWidth([width, height]: [number, number], target: number): number {
  if (height <= target) return width;
  const scaled = Math.max(1, Math.floor((width * target) / height));
  return scaled + (scaled % 2);
}

/** `size` defaults to the 2:3 generated card. Variants that would be the same pixels are listed once. */
export function coverSrcset(path: string, query: string, size: [number, number] = [680, 1020]): string {
  const suffix = query ? `?${query}` : '';
  const seen = new Set<number>();
  return VARIANTS.flatMap(([name, height]) => {
    const width = variantWidth(size, height);
    if (seen.has(width)) return [];
    seen.add(width);
    return `${path}/${name}${suffix} ${width}w`;
  }).join(', ');
}
