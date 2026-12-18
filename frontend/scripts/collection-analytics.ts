import { CATEGORIES } from "./entity-index";

const LANGUAGES = [
  ["ind", "Indonesia"],
  ["msa", "Melayu"],
  ["eng", "Inggris"],
  ["other", "Lainnya"],
  ["unset", "Tidak diketahui"],
];
const SPELLINGS = [
  ["van_ophuijsen", "Ejaan Van Ophuijsen"],
  ["soewandi", "Ejaan Soewandi"],
  ["modern", "Ejaan modern"],
] as const;

type AnalyticsBook = {
  id: number;
  formats: string[];
  languages: string[];
  pubdate?: string | null;
  timestamp?: string | null;
};
type SentimentProfile = { score: number; trend?: (number | null)[] };
type BookTextProfile = {
  words?: number | string | null;
  spelling?: string;
  sentiment?: SentimentProfile | null;
};
type SentenceToneProfile = {
  score: number;
  positive_share?: number | null;
  emotions?: [string, number][];
};
type EntityCategory = (typeof CATEGORIES)[number];
type EntityRecord = Partial<Record<EntityCategory, [string, number][]>>;
type EntityAttempt = {
  book: number;
  outcome?: string;
  sentences?: number | string | null;
  at?: string;
};
type EntityStore = { version: number | null; builtAt: string | null };
type CollectionAnalyticsInput = {
  books: AnalyticsBook[];
  bookText: Map<number, BookTextProfile>;
  sentenceTone: Map<number, SentenceToneProfile>;
  entities: Map<number, EntityRecord>;
  entityStore: EntityStore;
  attempts?: EntityAttempt[] | null;
};
type CollectionAnalyticsOptions = { now?: string };
type Cohort = { key: string; label: string; books: number; tokens: number };
type SpellingKey = "van_ophuijsen" | "soewandi" | "modern";
type SpellingTotal = { key: SpellingKey; label: string; books: number };
type SpellingDecade = {
  key: string;
  label: string;
  van_ophuijsen: number;
  soewandi: number;
  modern: number;
  books: number;
};
type DecadeBucket = {
  key: string;
  label: string;
  books: number;
  tokens: number;
  tone: number[];
  positive: number[];
  sentiment: number[];
  emotions: Map<string, number>;
  emotionBooks: number;
  arc: number[][];
  spelling: SpellingDecade;
};

function isSpellingKey(value: string | undefined): value is SpellingKey {
  return value === "van_ophuijsen" || value === "soewandi" || value === "modern";
}

function reliableYear(book: AnalyticsBook): number | null {
  if (!book.pubdate || book.pubdate.slice(0, 10) === "0101-01-01") return null;
  const published = Date.parse(`${book.pubdate.slice(0, 10)}T00:00:00Z`);
  const timestamp = book.timestamp ? Date.parse(`${book.timestamp.slice(0, 10)}T00:00:00Z`) : NaN;
  if (
    !Number.isFinite(published) ||
    (Number.isFinite(timestamp) && timestamp - published <= 31 * 86400000)
  )
    return null;
  return Number(book.pubdate.slice(0, 4));
}

function median(values: number[]): number | null {
  if (!values.length) return null;
  values.sort((a, b) => a - b);
  const middle = Math.floor(values.length / 2);
  return values.length % 2 ? values[middle] : (values[middle - 1] + values[middle]) / 2;
}

function decade(year: number | null): string | null {
  if (year === null || year < 1800 || year > 2029) return null;
  return year < 1900 ? "pre1900" : String(Math.floor(year / 10) * 10);
}

function decadeLabel(key: string): string {
  return key === "pre1900" ? "Sebelum 1900" : `${key}–${Number(key) + 9}`;
}

function summarizeAttempts(attempts: EntityAttempt[] | null | undefined) {
  if (!attempts?.length) return null;
  const latest = new Map<number, EntityAttempt>();
  for (const attempt of attempts) latest.set(attempt.book, attempt);
  let failed = 0;
  let sentences = 0;
  let lastAt: string | null = null;
  for (const attempt of latest.values()) {
    if (attempt.outcome === "failed") failed += 1;
    sentences += Number(attempt.sentences) || 0;
    if (typeof attempt.at === "string" && (lastAt === null || attempt.at > lastAt))
      lastAt = attempt.at;
  }
  return { books: latest.size, failed, sentences, last_at: lastAt };
}

/** Build the collection dashboard snapshot without changing any input records. */
export function buildCollectionAnalytics(
  { books, bookText, sentenceTone, entities, entityStore, attempts }: CollectionAnalyticsInput,
  options: CollectionAnalyticsOptions = {},
) {
  const coverage = {
    total: books.length,
    text: 0,
    entities: entities.size,
    sentenceTone: sentenceTone.size,
    sentiment: 0,
    reliableDate: 0,
    languageKnown: 0,
  };
  const formats = new Map<string, Cohort>([
    ["pdf", { key: "pdf", label: "PDF", books: 0, tokens: 0 }],
    ["epub", { key: "epub", label: "EPUB", books: 0, tokens: 0 }],
  ]);
  const languages = new Map<string, Cohort>(
    LANGUAGES.map(([key, label]) => [key, { key, label, books: 0, tokens: 0 }]),
  );
  const totals = new Map<SpellingKey, SpellingTotal>(
    SPELLINGS.map(([key, label]) => [key, { key, label, books: 0 }]),
  );
  const buckets = new Map<string, DecadeBucket>();
  for (const profile of bookText.values()) {
    if (profile.sentiment != null) coverage.sentiment += 1;
    if (isSpellingKey(profile.spelling)) totals.get(profile.spelling)!.books += 1;
  }
  for (const book of books) {
    const year = reliableYear(book);
    if (year !== null) coverage.reliableDate += 1;
    if (book.languages.length) coverage.languageKnown += 1;
    const profile = bookText.get(book.id);
    if (!profile) continue;
    coverage.text += 1;
    const tokens = Number(profile.words) || 0;
    const format = book.formats.some((value) => value.toLowerCase() === "epub") ? "epub" : "pdf";
    const language =
      ["ind", "msa", "eng"].find((code) => book.languages.includes(code)) ??
      (book.languages.length ? "other" : "unset");
    for (const cohort of [formats.get(format)!, languages.get(language)!]) {
      cohort.books += 1;
      cohort.tokens += tokens;
    }
    const key = decade(year);
    if (key === null) continue;
    let bucket = buckets.get(key);
    if (!bucket) {
      bucket = {
        key,
        label: decadeLabel(key),
        books: 0,
        tokens: 0,
        tone: [],
        positive: [],
        sentiment: [],
        emotions: new Map<string, number>(),
        emotionBooks: 0,
        arc: Array.from({ length: 16 }, () => [] as number[]),
        spelling: {
          key,
          label: decadeLabel(key),
          van_ophuijsen: 0,
          soewandi: 0,
          modern: 0,
          books: 0,
        },
      };
      buckets.set(key, bucket);
    }
    bucket.books += 1;
    bucket.tokens += tokens;
    const tone = sentenceTone.get(book.id);
    if (tone) {
      bucket.tone.push(tone.score);
      if (tone.positive_share != null) bucket.positive.push(tone.positive_share);
      if (tone.emotions?.length) {
        bucket.emotionBooks += 1;
        for (const [code, share] of tone.emotions)
          bucket.emotions.set(code, (bucket.emotions.get(code) ?? 0) + share);
      }
    }
    if (profile.sentiment != null) {
      bucket.sentiment.push(profile.sentiment.score);
      for (let section = 0; section < 16; section += 1) {
        const value = profile.sentiment.trend?.[section];
        if (value != null) bucket.arc[section]!.push(value);
      }
    }
    if (isSpellingKey(profile.spelling)) {
      bucket.spelling[profile.spelling] += 1;
      bucket.spelling.books += 1;
    }
  }
  const ordered = [...buckets.values()].sort(
    (a, b) =>
      (a.key === "pre1900" ? 1800 : Number(a.key)) - (b.key === "pre1900" ? 1800 : Number(b.key)),
  );
  const kinds: Record<string, { books: number; mentions: number }> = {};
  const names: Record<string, number> = {};
  for (const category of CATEGORIES) {
    const distinct = new Set<string>();
    let count = 0;
    let mentions = 0;
    for (const record of entities.values()) {
      const rows = record[category] ?? [];
      if (rows.length) count += 1;
      for (const [name, total] of rows) {
        distinct.add(name.trim().toLowerCase());
        mentions += Number(total) || 0;
      }
    }
    kinds[category] = { books: count, mentions };
    names[category] = distinct.size;
  }
  return {
    generated_at: options.now ?? new Date().toISOString(),
    total_books: books.length,
    coverage,
    cohorts: {
      formats: [...formats.values()],
      languages: [...languages.values()],
      decades: ordered.map(({ key, label, books, tokens }) => ({ key, label, books, tokens })),
    },
    pulse: ordered.map((bucket) => ({
      key: bucket.key,
      label: bucket.label,
      books: bucket.books,
      toneBooks: bucket.tone.length,
      toneMedian: median(bucket.tone),
      positiveShareMedian: median(bucket.positive),
      sentimentBooks: bucket.sentiment.length,
      sentimentMean: bucket.sentiment.length
        ? bucket.sentiment.reduce((sum, value) => sum + value, 0) / bucket.sentiment.length
        : null,
      emotions: [...bucket.emotions]
        .map(([code, share]): [string, number] => [code, share / bucket.emotionBooks])
        .sort((a, b) => b[1] - a[1] || a[0].localeCompare(b[0]))
        .slice(0, 6),
      arc: bucket.arc.map((values) => (values.length >= 10 ? median(values) : null)),
    })),
    spelling: {
      totals: [...totals.values()],
      decades: ordered.filter((bucket) => bucket.spelling.books).map((bucket) => bucket.spelling),
    },
    entities: {
      version: entityStore.version,
      built_at: entityStore.builtAt,
      books: entities.size,
      kinds,
      names,
      attempts: summarizeAttempts(attempts),
    },
  };
}
