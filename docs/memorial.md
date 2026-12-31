# Memorial mailing-list snapshots

Astro reads the committed zstd snapshots (Bun only: run the dev server with `bun --bun run dev`) from `frontend/src/data/memorial/` via the existing read-only Compose mount. Run the frontend from `frontend/`. No external mail service or separate snapshot transfer is needed. A missing catalogue produces an empty directory. These records are public in Git: `noindex` is not access control. Never add raw mailboxes, sessions or private ledgers.

## Refresh

1. In the companion `pustaka-taratsa-scraper` checkout, run `.venv/bin/python -m sources.memorial /path/to/empty-staging-directory` on the reviewed sources and verified EPUB ledgers. Keep staging outside this checkout.
2. From this repository root, run `bun scripts/export-memorial.ts /path/to/empty-staging-directory`. It checks IDs, month totals and zstd round trips before installing the files. Each plain JSON file below is stored with a `.zst` suffix. Pass a second directory to test elsewhere.
3. Review the changed files, counts, publication scope and source links before committing. Remove any obsolete tracked months separately. Deploy the checkout and frontend together. No automatic upstream refresh occurs. Linux-Programming is a partial snapshot; IndoWLI has 120 full messages (2001-2003); its 2006-2007 entries are index only. The nine motorcycle lists are partial copies from the b4r0n 1657 blog, dated by blog publication. Dokter is a partial recovery dated by month; undated messages are only in its EPUB.

- `lists.json`: array of `{slug,name,note,count,months,books}`. Use trusted lowercase slugs, month keys `YYYY-MM` mapped to positive counts, and numeric Pustaka book IDs in `books` keyed by month. Include single-message months.
- `<slug>/headers.json`: newest-first array of `[id,date,subject,sender]` strings. IDs are stable within a list. Dates begin with `YYYY-MM`.
- `<slug>/YYYY-MM.json`: map from ID to `[httpsSourceUrl,plainTextOrNull]`. Null denotes an index entry, not a recovered message.

Smoke test: open `/memorial/linux-aktivis/?bulan=1999-01`, follow message 805, then return to the filtered view. Check `/memorial/indowli/1/` for the index-only notice and an unknown slug for 404.