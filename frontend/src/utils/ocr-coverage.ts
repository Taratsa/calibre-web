import { getAllBooks } from '~/data';
import { readDataJson } from '~/data/load';

const FORMATS = ['pdf', 'epub'] as const;

let coverage: { format: (typeof FORMATS)[number]; total: number; cached: number; missing: number }[] | undefined;

/** How many catalogue PDFs and EPUBs had stored text at seed time. Computed once; only the counts are kept. */
export function ocrCoverage() {
  if (!coverage) {
    const ready = readDataJson<Record<'pdf' | 'epub', Record<string, string>>>('ocr-ready', false);
    const counts = FORMATS.map((format) => ({ format, total: 0, cached: 0, missing: 0 }));
    for (const book of getAllBooks()) {
      for (const row of counts) {
        if (!book.formats.some((value) => value.toLowerCase() === row.format)) continue;
        row.total++;
        if (ready[row.format]?.[book.id]) row.cached++;
        else row.missing++;
      }
    }
    coverage = counts;
  }
  return coverage;
}
