# Memorial mailing-list snapshots

`/memorial/` reads `frontend/src/data/memorial/` from the existing read-only Astro data mount. Without a snapshot the directory shows an empty state. Do not commit the messages. Check publication scope before installing a snapshot: `noindex` is not access control.

From the companion pustaka-taratsa-scraper checkout run `.venv/bin/python -m sources.memorial /path/to/staging/memorial`. Review the snapshot and install the complete directory under the data mount. Keep the previous snapshot available for rollback. Refresh after uploading new EPUBs; the page does not scrape live sources.

- `lists.json`: array of `{slug,name,note,count,months,books}`. Use trusted lowercase slugs, month keys `YYYY-MM` mapped to positive counts, and numeric Pustaka book IDs in `books` keyed by month. Include single-message months.
- `<slug>/headers.json`: newest-first array of `[id,date,subject,sender]` strings. IDs are stable within a list. Dates begin with `YYYY-MM`.
- `<slug>/YYYY-MM.json`: map from ID to `[httpsSourceUrl,plainTextOrNull]`. Null denotes an index entry, not a recovered message.

Smoke test: open `/memorial/linux-aktivis/?bulan=1999-01`, follow message 805, then return to the filtered view. Check `/memorial/indowli/1/` for the index-only notice and an unknown slug for 404.
