# Backlog

Open work that is decided but not done. Permanent behaviour lives in `AGENTS.md`; this file is for what is pending,
why, and how to finish it. Remove an item when it ships (and move what is permanent into `AGENTS.md`).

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

## Homepage entity ranking: where a name should link (undecided)

**Status (2026-12-08):** the names in "Tokoh, organisasi, dan tempat" (`components/EntityRanking.astro`) are plain
text. Two links are kept as candidates; **the owner decides later**, nothing is built for either.

1. **Full-text phrase search**, `/search/text/?q="<name>"`. Searches inside every book, highlights the name and links to
   the reader. Needs no new data, page or Caddy rule. Its numbers are far larger than the table's, because the table
   only covers the books the entity job has processed (1,719 of 26,500 on 2026-12-08): Sukarno 102 books in the table
   against ~1,683 in full-text, Munir 27 against ~439, PKI 97 against ~2,613 (full-text counts read off the results page's
   "N buku", approximate). If chosen, add one sentence under the table saying the link searches the whole library.
2. **Catalog search**, `/search/?q=<name>`. Closer to the table's numbers (Sukarno 168, Munir 33, PKI 531) but it only
   matches titles, authors and tags, so for a person it mostly finds books with the name in the title, not books about them.

A third idea, a page per name listing exactly the books the model found it in, was **not** kept: it needs book ids per
name in the seed, new pages and sitemap entries, and would look incomplete until the v4 run covers the library.

A spelling variant links to its own spelling under either option ("Djakarta" misses "Jakarta"), because the ranking does
not fold old and new spelling.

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
