# Preservation assessment (baseline 2026-12-16)

Frameworks: NDSA Levels of Digital Preservation v2.1 (https://www.ndsa.org/publications/levels-of-digital-preservation/,
matrix https://osf.io/u8m3w/) and DPC Rapid Assessment Model (https://www.dpconline.org/digipres/implement-digipres/dpc-ram).
This is a self-assessment from the repository and host, not an audit. "Met" means the mechanism exists AND has been
run; a mechanism that exists but has not run is "built, not run".

Re-run after each item in "Open actions" is closed, and date the new column.

## NDSA Levels

| Area | L1 (Know) | L2 (Protect) | L3 (Monitor) | L4 (Sustain) |
|---|---|---|---|---|
| Storage | **No**: one disk (`/dev/vda3`, 91% used). `scripts/backup.sh` built, destination not configured, never run. | No | No | No |
| Integrity | Built, not run: `fixity_file` + `taratsa_backend fixity` record SHA-256 at upload and verify on demand. Existing library has no baseline yet. Virus check: not done. | Partial: verify on move/copy is the backup's `restic check` / `rclone check`, not yet run. Integrity info backed up separately: `manifest.sha256` goes in the backup. | Built, not run: `fixity all <limit>` re-reads oldest-verified first; add a cron line. | No |
| Control | Yes: roles, `audit_log`, admin-only destructive routes. | Yes (documented in `AGENTS.md`). | Partial: audit log records who; no periodic review. | No |
| Metadata | Yes: `metadata.db`, per-book `metadata.opf` (Calibre backup task), OAI-PMH/OPDS. Inventory backup: in `scripts/backup.sh`. | Partial: Calibre descriptive metadata only; no technical/preservation metadata beyond checksum and `kind`. | No | No |
| Content | Partial: format = `data.format`; `fixity_file.kind` verifies type/structure on every pass. | Partial: structural check for PDF/EPUB only. | No format-obsolescence watch. | No |

Environmental sustainability (new in v2.1): not assessed. Relevant facts to feed the guide: 268 GB library, ~50k WebP
thumbnails and a 1 GB Manticore index are derived and rebuildable; the OCR cache (2.1 GB) and corpus analysis are
derived. A second full copy doubles storage by design; `restic` deduplicates and `rclone` mirrors, so prefer restic.

## DPC RAM (11 sections; 0-4 scale is the DPC's; scores need the RAM spreadsheet, so only direction here)

| Section | Direction | Evidence / gap |
|---|---|---|
| A Organizational viability | Weak | Single maintainer; no succession or exit plan. |
| B Policy and strategy | Started | `/kebijakan-preservasi/` published 2026-12-16 (commitments + honest status). No procedures document. |
| C Legal and ethical | Partial | Takedown contact in footer/about; policy states takedown handling. No per-item rights register; much of the collection is banned/withdrawn material. |
| D IT capability | Partial | Docker stack, health checks, metrics; single host. |
| E Continuous improvement | Started | This document. |
| F Community | Partial | OPDS, OAI-PMH; no DPC/NDSA engagement. |
| G Acquisition, transfer and ingest | Partial | Upload checks magic bytes; ingest now records a checksum. Bulk imports (bot) go through the same code. |
| H Bitstream preservation | Weak | See Storage and Integrity above. |
| I Content preservation | Weak | Type check only; no migration plan. |
| J Metadata management | Good | Calibre + OPF + audit log. |
| K Discovery and access | Strong | OPDS 1.2/2.0, OAI-PMH, sitemaps, full-text, JSON-LD, accessibility statement. |

## Open actions (in order)

1. **Run the first checksum pass** over the live library (~270 GB; read time unmeasured, expect tens of minutes at disk
   speed). `docker exec calibre-web-automated /usr/local/bin/taratsa_backend fixity all 0`, or `/admin/fixity`. Review
   every `corrupt`, `missing` and non-`ok` structure row. Expected baseline: 4 `missing` (books 2074, 2101, 2160, 24648)
   and no `wrong-type`; a first-bytes check on 2026-12-16 of all 29,364 files (14,411 PDF, 14,953 EPUB) found every type
   correct. That check cannot see truncation or a corrupt zip, which is what the structural check in the pass adds.
2. **Choose a destination and configure `~/.config/pustaka/backup.env`** (`BACKUP_TOOL`, repository/remote). Needs a
   host with ~270 GB free that is not this disk. Neither `restic` nor `rclone` is installed on this host today.
3. **Run `scripts/backup.sh run`**, then `scripts/backup.sh restore-test`. Cron suggestion (not installed):
   `30 3 * * * /home/devuser/workspaces/calibre-web/scripts/backup.sh run` and a weekly `restore-test`.
4. Re-run this assessment; update the "Status saat ini" section of `frontend/src/pages/kebijakan-preservasi.astro`.
5. Decide on a rights register and an exit/succession note for A and C.

## What changed in code (2026-12-16)

- `rust/backend/src/fixity.rs`, `fixity_job.rs`, `fixity_admin.rs`: `fixity_file` table (app.db), verify pass,
  `/admin/fixity`, manifest download, CLI `fixity` and `fixity-manifest`.
- Uploads (`book_create.rs`, `format_upload.rs`) record the checksum; book and format delete drop it.
- PDF "replace" (`pdf_audit.rs` `PdfCompress`) now refuses unless the original equals its recorded checksum AND that hash is in
  `data/backup/confirmed.sha256` (written only by `scripts/backup.sh` after the copy verified).
  `REPLACE_WITHOUT_BACKUP=1` waives the second condition for an operator who holds a copy this program cannot see.
