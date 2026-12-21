export type PageEntry = number | '…';

/** The "go to page" box is offered from this many pages up; a short list is quicker to click through. */
export const JUMP_MIN_PAGES = 8;

/** A page number no real list reaches. The pager asks the caller's link builder for this page once and the script swaps in the typed number. */
export const PAGE_PLACEHOLDER = '999999999';

/**
 * The page numbers to link: the first, the last and `around` either side of the current page. A gap of one page shows
 * that page (a lone `…` would hide a single link), a longer gap is one `…`.
 */
export function pageWindow(page: number, totalPages: number, around = 2): PageEntry[] {
  const shown: number[] = [];
  for (let n = 1; n <= totalPages; n++) {
    if (n === 1 || n === totalPages || Math.abs(n - page) <= around) shown.push(n);
  }
  const entries: PageEntry[] = [];
  shown.forEach((n, index) => {
    const gap = index === 0 ? 0 : n - shown[index - 1] - 1;
    if (gap === 1) entries.push(n - 1);
    else if (gap > 1) entries.push('…');
    entries.push(n);
  });
  return entries;
}

/** The page a "go to page" box asks for: a whole number from 1 to `totalPages`, else null. */
export function jumpTarget(raw: string, totalPages: number): number | null {
  if (!/^\s*\d{1,7}\s*$/.test(raw)) return null;
  const target = Number(raw);
  return target >= 1 && target <= totalPages ? target : null;
}

/** The link for `target`: page 1 is the list's own first-page URL (the path form has no `/page/1/`), the rest fill the template. */
export function jumpHref(target: number, firstHref: string, template: string): string {
  return target === 1 ? firstHref : template.replace(PAGE_PLACEHOLDER, String(target));
}
