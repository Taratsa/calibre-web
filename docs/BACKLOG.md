# Backlog

Open work that is decided but not done. Permanent behaviour lives in `AGENTS.md`; this file is for what is pending,
why, and how to finish it. Remove an item when it ships (and move what is permanent into `AGENTS.md`).

## Off-host backup destination (NDSA Storage L1)

**Status (2026-12-16):** the tooling is built, the destination is not chosen, so there is still ONE copy of the library
(`library/` ~268 GB plus `data/` ~15 GB on one disk, `/dev/vda3`, 91% used), and the policy page
`/kebijakan-preservasi/` says so. PDF replace does not wait for this: it keeps each original beside the data directory,
but that is the same disk, so it guards against a bad compression, not against losing the disk. Kept originals grow with
every replace, which costs space on a nearly full disk. Assessment: [`preservation-assessment.md`](preservation-assessment.md).

**Decide:** a destination with ~300 GB free that is not this disk (the Tailscale GPU host `100.73.167.16` if it has the
space, or object storage). Prefer `restic` (dedup, `restic check --read-data-subset`) over an `rclone` mirror.

**To finish**
1. Install `restic` (or `rclone`) on this host; neither is present.
2. Write `~/.config/pustaka/backup.env`: `BACKUP_TOOL=restic`, `RESTIC_REPOSITORY=...`, `RESTIC_PASSWORD_FILE=...` (see the
   header of `scripts/backup.sh`). Keep a copy of the repository password somewhere other than this host: lose it and the backup is unreadable.
3. The first checksum pass ran on 2026-12-16 (baselines exist; details in `AGENTS.md`). Before the first backup, run
   `docker compose exec calibre-web-backend /usr/local/bin/taratsa_backend fixity all 0` once more: this is the first real
   verification (every file is compared with its baseline), expect 0 corrupt/changed and the same 4 never-recorded
   `missing` files (2074, 2101, 2160, 24648). Five files are damaged and were baselined as they are (6966, 8365,
   7501-7503); replace or remove them first, or the backup will faithfully copy damage.
4. `scripts/backup.sh run`, then `scripts/backup.sh restore-test`; add cron lines (nightly `run`, weekly `restore-test`,
   `status` for alerting) and measure the first run's duration.
5. Update the "Status saat ini" section of `frontend/src/pages/kebijakan-preservasi.astro`, re-run the assessment, and
   delete this item.

## 7-class Indonesian emotion model (v7 delivered, NOT adopted)

**Status (2026-11-30):** the GPU run came back as `emotion_id_v7` (`/tmp/emotion_id_v7_handback.tar.gz`, 410 MB, SHA-256
of the three model files verified, class order as specified) and was re-scored here. **Decision: do not integrate.**
The tarball is not in the repo; keep it only if the retrain below is wanted. Prompt:
[`docs/backlog/indonesian-emotion-7class-training-prompt.md`](backlog/indonesian-emotion-7class-training-prompt.md).

### Fair re-score (2026-11-30)
Both models were scored in Rust on the production inference path (`ort` 2.0.0-rc.15, `tokenizers`, the image's
`libonnxruntime.so`, 4 threads, batch 16), BRIGHTER `ind` test (851) and dev (156), same protocol. The harness
reproduced both published results (v7 AUC to three decimals, 509 vs the reported 510 hits of 762; shipped 59.3% vs the
published 59%). Findings:
- **The headline 66.9% vs 59% is not like for like.** v7's 762 excludes the 89 texts it calls *contempt* (BRIGHTER has no
  such label); the 59% baseline counts all 851. On all 851 (contempt = miss, what the page would show): shipped
  505/851 = 59.3%, v7 509/851 = 59.8%, paired bootstrap 95% CI for v7 minus shipped **[-2.9, +4.1] points**: noise. On
  v7's 762: 60.8% vs 66.8%; if the shipped model also keeps only its 762 most confident texts: 62.5% vs 66.8%. The
  shipped model is right on only 47.2% of the 89 texts v7 abstains on, so they are harder than average. Dev (156):
  53.2% vs 58.3%, CI [-2.6, +12.8], too small to conclude.
- **AUC, v7 minus shipped (95% CI):** sadness **+0.042 [+0.007, +0.078]** (the only difference excluding zero), anger
  +0.007 [-0.033, +0.046], joy -0.010 [-0.038, +0.017], fear 0.000 [-0.058, +0.053]. v7's "joy and fear fall short" is
  noise, and so is its "anger beats". Disgust 0.593 and surprise 0.606 are above chance but weak; v7 predicts disgust on
  only 6 of 851 texts, so the page would almost never show it.
- **Costs not in the delivered report:** only the classifier layer is int8 (full int8 fell to 72% label agreement), so
  the file is 442 MB (shipped: 125 MB) and runs 31-34 sentences/s against 70-86/s here, so the tone pass restart would
  take well over the 22 hours estimated below. It needs IndoBERTweet's tweet normalisation (demojize, lower-case,
  `@mention` -> `@USER`); without it test precision on all 851 falls to 56.1% and joy AUC to 0.777, so a Rust port of that
  step would be part of any integration. The shipped model gets 58.5% with the same normalisation (no gain).
- **Retrain if wanted:** more human-labelled Indonesian data (not just the 2,243 EmoTweetID rows) is what could lift
  disgust and surprise; MALEO (gated) is the candidate. Judge by this same paired comparison, on all 851 texts.

### Original plan (kept for the retrain)

**Why:** the shipped Indonesian emotion model (`StevenLimcorn/indonesian-roberta-base-emotion-classifier`, EmoT, 5
classes: sadness, anger, love, fear, happy) cannot answer *surprise* or *disgust*. On BRIGHTER's 851 human-labelled
Indonesian texts those two labels cover 269 and 167 texts and can never be predicted. Measured against BRIGHTER
(`ind` test, int8 model): AUC joy 0.82, anger 0.78, sadness 0.77, fear 0.71; top-label precision 59%; 405 of 851 texts
carry more than one human label, so single-label precision understates it.

**Data decided on**
- Train: `mahalisyarifuddin/emotweetid-ekman7` (CC BY 4.0), config `anger_split_balanced`, 2,243 tweets, 8:1:1.
  Human labels by three psychology students (EmoTweetID, *Data in Brief* 68:113119), except that the `anger` pool
  (475) was split into anger (289) and contempt (186) by an automatic classifier, so *contempt* is machine-labelled.
- Test: `brighter-dataset/BRIGHTER-emotion-categories`, config `ind` (CC BY 4.0), 851 test + 156 dev, multi-label.
- Rejected: `talithaolga/Indonesian-Emotion-Classification` (no licence, likely LLM-generated),
  `LorthGyu/indonesian-emotion` (267 rows, partly synthetic). MALEO (`maleo-ai/maleo-emotion`,
  `dikal/maleo-emotion-annotated`) is gated and unseen: request access, judge later.
- The shipped model was picked on EmoT test, then confirmed on EmoT validation (73.4 vs 56.0 and 44.6 for the
  alternatives), so the choice stands; the 72.1 in `AGENTS.md` is test-set optimistic by about one point.

**Acceptance** (from the prompt): higher top-label precision than 59% AND at least the baseline AUC on the four shared
labels AND disgust/surprise ranked above chance on BRIGHTER. Otherwise keep the current model.

**To integrate the result** (`emotion_id_v7/`: `model_quantized.onnx`, `tokenizer.json`, `config.json`, `SHA256SUMS`)
1. Verify the SHA-256 and the report; check class order is anger, contempt, disgust, enjoyment, fear, sadness, surprise.
2. Dockerfile `models` stage: replace the `emotion_id` download+export with a pinned copy of the delivered files
   (or host them as a release asset) and update the six SHA-256 lines. Remove the `emotion_id` export call.
3. `rust/taratsa_text/src/emotions.rs`: PAD_ID depends on the base model (RoBERTa 1, BERT 0): read `pad_token_id` from
   `config.json` instead of the constant.
4. Page labels (`frontend/src/pages/book/[id]/index.astro`, `emotionNames`): add `enjoyment` -> "Senang" (`contempt`,
   `disgust`, `surprise` already map to Meremehkan, Jijik, Terkejut).
5. Bump `SENTENCE_TONE_VERSION` in `rust/taratsa_text/src/constants.rs`, rebuild the image, recreate Flask, restart the pass
   (about 22 hours), then `./build-frontend.sh`.
6. Update `AGENTS.md` (model, numbers, attribution for EmoTweetID and BRIGHTER) and re-check the dominant-label rule
   in `tone::rank_emotion_labels` (more classes make a >50% top label rarer).

**Time:** GPU fine-tune is minutes to an hour; on this CPU box it would have been about 4-7 hours, which is why it
moved to the GPU machine. Integration here is about 40 minutes plus the pass restart.

## Validate the 3000 px cap of the lossy PDF compression against OCR

**Status (2026-12-19):** `LOSSY_MAX_EDGE_PX` (3000, `rust/backend/src/pdf_audit.rs`) came from one book (28549, PSNR only), so
the "Also shrink large page images" option (`lossy=1`) has no OCR evidence behind it. The replace mode deletes the original
and there is no off-host backup, so a bad cap is unrecoverable. Compression itself is in
[`AGENTS.md`](../AGENTS.md) ("PDF compression audit and compression").

**What was measured** (TurboOCR at `100.73.167.16:8020`, the app's request parameters, Ghostscript 10.05.1 with the exact
`gs_command` flags, long-edge caps 4000/3500/3000/2500/2048 px, original OCR run twice = identical, so differences are
compression):
- 4 born-digital documents rasterized to ~4200 px JPEG (known text): word recall 87.9% original, 87.8% at 3000, 87.6% at
  2500, 87.1% at 2048, 87.6% at 1500. Clean pages lose almost nothing.
- 21 newspaper pages (JPEG/JPX, 3172-7380 px, 12 titles). The embedded text layer was the only reference and is weak: on 13
  of 21 pages even the original OCR agrees under 25% with it. On the 8 usable pages, mean change in word F1 vs the layer was
  -0.3 (4000), +0.4 (3000), +0.9 (2500), +2.3 (2048) points, but single pages moved 5-7 points either way at 3000 px and
  below. **Inconclusive**: neither "3000 is safe" nor "3000 is too aggressive" is shown.
- The one dense 1914 newspaper (21731) fell from 89.9% to 40.7% overlap with its own original OCR between 3000 and 1500 px.
- Sizes: at 3000 px a page is ~68% of the original, but 100-137% for small 75 ppi JPX scans (Ghostscript re-encodes them
  larger). `compress_pdf` already refuses a result that is not smaller, so this is a no-op, not a regression.
- TurboOCR `autorotate` flipped a page's orientation in 7 of 87 compressed runs (e.g. 30870 lost 18 points at 3500 and 3000
  px because it was read sideways). That is OCR instability, not compression, but a replaced PDF can inherit it.

**To finish**
1. Pick 10-20 newspaper pages across the three size bands (3000-3700, 4400-4800, 6000-7400 px) and hand-correct their text
   (a human, not the embedded layer). Ground truth is what is missing.
2. Re-run the sweep at 3000, 3500, 4000 px and the original with the app's TurboOCR parameters, ONE request at a time, and
   score CER/WER against the corrected text. Decide the acceptable loss first (for example mean CER +0.5 points, no page
   over +2).
3. Keep `LOSSY_MAX_EDGE_PX` or change it; put the numbers in `AGENTS.md` and delete this item. Consider showing the OCR
   risk on the button, or refusing lossy for newspapers, if the dense pages degrade.

**Gotcha found on the way:** two concurrent `/ocr/stream` requests made 16 of 108 large-page requests fail with
`PDF_RENDER_FAILED`; every one passed when retried alone. `OCR_LOCK` in `ocr_extract.rs` already serialises requests inside
the backend, so keep that when adding a second OCR worker (the queue's `OcrScan` is `parallel_safe` only against other task
kinds, never against itself, but a shell `ocr-scan` or a reader request is a second caller outside that rule).

## Parallel queue workers: not yet built or deployed

**Status (2026-12-19):** the code is written (`jobs.rs` `Queue::set_workers`/`parallel_safe`, `queue_admin.rs`
`POST /admin/queue-workers`, dashboard select "Tasks running at once", tests in `jobs::tests`) but uncommitted and not in an
image. The tree does not compile because of someone else's pending change: `rust/backend/src/analysis_job.rs:527` calls
`Builder::with_stopwords(stopwords, language_words)` with two arguments while `rust/taratsa_text/src/corpus.rs` takes one.
In a scratch copy with that one call patched, `jobs::` and `admin_dashboard::` pass (17 tests, 40 of 40 runs).

**To finish:** finish the `taratsa_text`/`analysis_job` change, then `cargo fmt --check && cargo clippy --release
--all-targets && cargo test --release` in `rust/backend`, build the image, set the dashboard value to 2, and watch a real
OCR scan beside a corpus rebuild. Not measured: contention between the OCR scan and a corpus rebuild on this disk, and
whether the search engine and the NER host tolerate two jobs. Default stays 1, so shipping it changes nothing until the setting is
raised. Document the setting in `AGENTS.md` ("Job queue and `/tasks`") when it ships.

## Related open items

- **Sentence-tone pass is running** (started 2026-11-26 17:3x, about 22 hours at ~970 books/hour, tone version 5).
  Nothing is published beyond the pages already deployed: when it finishes, run `./build-frontend.sh`, then commit
  `frontend/src/data` separately and push.
- **Unpushed commits** on `taratsa`: tone version 4 and 5 (`ecc57bf94`, `3e5bd2f15`) and two video commits from
  another session.
- **Pin model files to a commit hash** instead of `main` in the Dockerfile `models` stage (SHA-256 already makes a
  moved file fail the build, but a hash makes the failure reproducible).
- **`ort` is `2.0.0-rc.15`** (release candidate): re-check for a stable 2.0 before the next dependency review.
- **Label bands** ("cenderung positif/negatif" at +-0.25) and the lexicon emotion skew (sadness leads) need
  re-checking once the whole library is scored; today 185 of the first 224 books read "berimbang".
- **Book-level accuracy is unmeasured:** all numbers come from tweets and reviews. A hand-labelled sample of about 100
  sentences from this library would settle it.
- **Methods note** on the book page linking Kim and Klinger (2018), Reagan et al. (2016) and Bizzoni and Feldkamp
  (2023): offered, not done.

## Vector (semantic) search over book text

**Status (2027-01-01):** not built, by decision; everything else Luxir offers that fits is in use. Figures below are
estimates from Luxir's `docs/guide/vector-search.md` byte formulas; embedding speed was NOT measured.

**Size:** 4.24 M book passages + 0.23 M video passages = 4.47 M vectors.

| | 384 dims (e.g. multilingual-e5-small) | 768 dims (e.g. e5-base) |
|---|---|---|
| Vector column, `sq8` (`8 + dims` bytes) | ~1.8 GB | ~3.5 GB |
| Vector column, `f32` (`4 * dims`) | ~6.9 GB | ~13.7 GB |
| IVF/RaBitQ index | ~0.3 GB | ~0.5 GB |
| Extra RAM for fast search (`sq8` column + index cached, query model loaded) | ~2.5 GB | ~5 GB |
| One-off embedding on this CPU, 2 cores (assumes 50 / 15 passages per second) | ~1 day | ~3.5 days |
| One-off embedding on the GPU host (assumes 1,000 / 500 per second) | ~1.5 h | ~2.5 h |

- Disk is not the limit (135 GB free). RAM is: 15 GiB, 6.6 GiB available, 7.4 GB already in swap. Do not build this
  on this host without more RAM (at least 8 GB more) or a separate search host.
- Also needed: query embedding at request time (a second model in the backend or on the GPU host, plus its latency),
  embedding on every OCR/upload save, a full re-embed when the model changes, and hybrid ranking with BM25.
- **Before deciding:** measure embedding speed and result quality (Indonesian, Dutch, English, old spelling) on ~10,000
  passages against the current word search.

