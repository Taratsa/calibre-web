// The gallery's own sitemaps: one `/sitemaps/galeri-<n>.xml` per `sitemap_page_size` photos worth indexing (the
// backend's `indexable!` rule), each entry a photo page with its image (`<image:image>`: location, caption, title).
// They are built from the live backend on request, not from the reseeded snapshot, because a scan adds photos for days
// between reseeds. `/sitemap.xml` lists them beside the catalogue's chunks.
import { photoAlt, photoImagePath, photoPath, type SitemapPhoto } from './gallery';
import { SITE_URL } from './sitemap';

const SITEMAP_NAMESPACE = 'http://www.sitemaps.org/schemas/sitemap/0.9';
const IMAGE_NAMESPACE = 'http://www.google.com/schemas/sitemap-image/1.1';

function escapeXml(value: string): string {
  return value
    .replace(/&/g, '&amp;')
    .replace(/</g, '&lt;')
    .replace(/>/g, '&gt;')
    .replace(/"/g, '&quot;')
    .replace(/'/g, '&apos;')
    // XML 1.0 forbids the C0 controls (but tab, newline and carriage return); an OCR'd alt text can hold one.
    .replace(/[\u0000-\u0008\u000b\u000c\u000e-\u001f\ufffe\uffff]/g, '');
}

export const galleryChunkPath = (n: number): string => `/sitemaps/galeri-${n}.xml`;

/** How many gallery sitemap files `indexable` photos need at `pageSize` each; none when there is nothing to list. */
export const galleryChunkCount = (indexable: number, pageSize: number): number =>
  indexable > 0 && pageSize > 0 ? Math.ceil(indexable / pageSize) : 0;

export function renderGallerySitemap(photos: SitemapPhoto[]): string {
  const entries = photos
    .map((photo) => {
      const page = `${SITE_URL}${photoPath(photo.id)}`;
      const image = `${SITE_URL}${photoImagePath(photo.id)}`;
      return (
        `<url><loc>${escapeXml(page)}</loc><image:image><image:loc>${escapeXml(image)}</image:loc>` +
        `<image:caption>${escapeXml(photoAlt(photo))}</image:caption><image:title>${escapeXml(photo.title)}</image:title>` +
        `</image:image></url>`
      );
    })
    .join('');
  return (
    `<?xml version="1.0" encoding="UTF-8"?><urlset xmlns="${SITEMAP_NAMESPACE}" xmlns:image="${IMAGE_NAMESPACE}">` +
    `${entries}</urlset>\n`
  );
}
