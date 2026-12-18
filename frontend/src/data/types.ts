export type LangCode = string;

export interface AuthorRef { id: number; name: string }

export interface PublisherRef { id: number; name: string }

export interface Identifier { type: string; value: string }

export interface BookSummary {
  id: number;
  title: string;
  slug: string;
  authors: AuthorRef[];
  author_sort: string | null;
  tags: string[];
  publisher: PublisherRef | null;
  publishers: PublisherRef[];
  languages: LangCode[];
  pubdate: string | null;
  timestamp: string | null;
  last_modified: string | null;
  series: { id: number; name: string; index: number | null } | null;
  identifiers: Identifier[];
  formats: string[];
  cover_url: string;
  cover_og_url: string;
  has_cover: boolean;
  url: string;
  rating: { avg: number; count: number } | null;
}

export interface BookDataEntry {
  format: string;
  size: number | null;
  name: string;
}

export interface BookDetail extends BookSummary {
  comment: string | null;
  data: BookDataEntry[];
  /** Text profile from the corpus rebuild; absent when the book has no cached text. Lists are empty when too short. */
  text?: BookText;
}

/**
 * Corpus, sentence-tone and entity profiles are merged by `seed.mjs`. A book can have only one of them, so every
 * field is optional; read it with `?.` and a default.
 */
export interface BookText {
  spelling?: 'modern' | 'soewandi' | 'van_ophuijsen';
  /** Words in the book (all tokens, stopwords included). */
  words?: number;
  /** Percent of the library's books that have fewer words. */
  longer_than?: number;
  /** [word, count]: most frequent non-stopwords. */
  top?: [string, number][];
  /** [word, count]: words that are frequent here but rare in the other books (count x log(books / books using it)). */
  distinct?: [string, number][];
  /** [phrase, count]: key two- and three-word phrases. */
  phrases?: [string, number][];
  entities?: {
    person: [string, number][];
    location: [string, number][];
    organization: [string, number][];
    /** `EVT`: named events ("Pemilu 2024"). Absent from stores written before ENTITY_VERSION 5. */
    event?: [string, number][];
    /** `LAW`: laws and regulations ("UUD 1945"). */
    law?: [string, number][];
    /** Four-digit years read from `DAT` spans, as strings ("1965"), so a year is not printed with a thousands separator. */
    year?: [string, number][];
  };
  /** [book id, similarity 0-1]: the most similar books by distinctive words, best first; empty when none is close enough. */
  similar?: [number, number][];
  /**
   * Tone of the words from the corpus rebuild: (positive - negative) / hits, in [-1, 1], plus the weighted hit counts.
   * Null for books that are not scored (non-Indonesian language, or fewer than SENTIMENT_MIN_HITS hits).
   */
  sentiment?: {
    score: number;
    positive: number;
    negative: number;
    /** 16 sections from start to end of the book; null where a section had too few polarity words. */
    trend: (number | null)[];
    /** [emotion code, weighted hits], most frequent first; empty when the book has too few emotion words. */
    emotions: [string, number][];
  } | null;
  /**
   * Sentence-level tone from the transformer classifier (rust/taratsa_text/src/tone.rs), any language, independent of
   * `sentiment`: the mean polarity of a sampled sentences, calibrated across the library so 0 is the median book.
   * Absent when the classifier has not run or the book had too few sample sentences.
   */
  tone?: {
    /** Calibrated mean polarity in -1..1. */
    score: number;
    /** Share of the sampled sentences the classifier called positive or negative (not neutral), 0..1. */
    positive_share: number | null;
    /** Sentences the classifier read. */
    sentences: number;
    /** [emotion code, share]: the model's top three over the sampled sentences, most frequent first. */
    emotions: [string, number][];
    /** Which emotion model read the book ("id" or "en"); null when neither language applied. */
    emotion_language: string | null;
  };
}

export type EntityCategory = 'person' | 'organization' | 'location' | 'event' | 'law' | 'year';
export type EntityRelated = [category: EntityCategory, slug: string, name: string, sharedBooks: number];
export type DecadeKey = 'pre1900' | '1900' | '1910' | '1920' | '1930' | '1940' | '1950' | '1960' | '1970' | '1980' | '1990' | '2000' | '2010' | '2020';
type Cohort<K extends string> = { key: K; label: string; books: number; tokens: number };
export interface CollectionAnalytics {
  generated_at: string;
  total_books: number;
  coverage: { total: number; text: number; entities: number; sentenceTone: number; sentiment: number; reliableDate: number; languageKnown: number };
  cohorts: {
    formats: Cohort<'pdf' | 'epub'>[];
    languages: Cohort<'ind' | 'msa' | 'eng' | 'other' | 'unset'>[];
    decades: Cohort<DecadeKey>[];
  };
  pulse: {
    key: DecadeKey; label: string; books: number; toneBooks: number; toneMedian: number | null;
    positiveShareMedian: number | null; sentimentBooks: number; sentimentMean: number | null;
    emotions: [string, number][]; arc: (number | null)[];
  }[];
  spelling: {
    totals: { key: 'van_ophuijsen' | 'soewandi' | 'modern'; label: string; books: number }[];
    decades: { key: DecadeKey; label: string; van_ophuijsen: number; soewandi: number; modern: number; books: number }[];
  };
  entities: {
    version: number | null; built_at: string | null; books: number;
    kinds: Record<EntityCategory, { books: number; mentions: number }>;
    names: Record<EntityCategory, number>;
    attempts: null | { books: number; failed: number; sentences: number; last_at: string | null };
  };
}

export interface Author { id: number; name: string; sort: string }

/** Word cloud of an author's books (author pages). */
export interface AuthorText {
  /** Books of the author that have text. */
  books: number;
  /** [word, count, books using it]: the author's characteristic words, best first. */
  cloud: [string, number, number][];
}

/** One homepage ranking row: `[name, mentions, books, slug]` (see `EntityIndex`). */
export type EntityRow = [string, number, number, string];

/**
 * Library-wide ranking of the names the entity job found (`entity-index.json`, built by `scripts/entity-index.mjs`).
 * `mentions` sums each book's count (the whole text, as the model read it); `books`
 * is how many books list the name; `slug` addresses the name's own page under `/entitas/`. `version` is the entity
 * store's `ENTITY_VERSION`, i.e. which model the names came from.
 */
export interface EntityIndex {
  /** Books the entity job has processed. */
  books: number;
  version: number | null;
  built_at: string | null;
  person: EntityRow[];
  organization: EntityRow[];
  location: EntityRow[];
  event: EntityRow[];
  law: EntityRow[];
  /** Years rank in mention order like the rest, but the homepage lists them chronologically. */
  year: EntityRow[];
}

/** A name page's entry in `entity-pages.json`, keyed `<category>/<slug>` there. */
export interface EntityPage {
  name: string;
  mentions: number;
  /** `[book id, mentions in that book]`, most mentioned first. */
  books: [number, number][];
}

export interface SeriesEntry { id: number; name: string; sort: string | null }

export interface Publisher { id: number; name: string; sort: string | null }

export interface Category { id: number; name: string }

export interface Language { id: number; lang_code: string }

export interface RatingBucket { id: number; rating: number; count: number }
