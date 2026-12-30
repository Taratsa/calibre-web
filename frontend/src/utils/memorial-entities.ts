import { getEntityNames } from '~/data';
import { readDataJson } from '~/data/load';
import type { EntityPage } from '~/data/types';
import { ENTITY_KINDS, ENTITY_KIND_LABELS, entityHref } from './entities';

type Entry = { name: string; href: string; label: string };
type Node = { children: Map<string, Node>; entry?: Entry };
const words = (text: string) => text.replace(/\S+@\S+|https?:\/\/\S+/gi, ' ').match(/[\p{L}\p{N}]+/gu) ?? [];
let index: Node | undefined;

function directory() {
  const root: Node = { children: new Map() };
  for (const [category, kind] of Object.entries(ENTITY_KINDS)) {
    for (const { name, slug } of getEntityNames(category)) {
      const tokens = words(name);
      if (!tokens.length) continue;
      if (tokens.length === 1 && category !== 'year') {
        if (category === 'event' || category === 'law') continue;
        if (tokens[0].length < 5 && !/^[A-Z]{4}$/.test(name)) continue;
      }
      let node = root;
      for (const token of tokens) {
        const key = token.toLowerCase();
        let next = node.children.get(key);
        if (!next) node.children.set(key, next = { children: new Map() });
        node = next;
      }
      node.entry ??= { name, href: entityHref(category, slug)!, label: ENTITY_KIND_LABELS[kind] };
    }
  }
  return root;
}

const byBook = new Map<number, [Entry, number][]>();

export function extractedEntities(ids: number[]) {
  if (!byBook.size) {
    const pages = readDataJson<Record<string, EntityPage>>('entity-pages', false);
    for (const [key, page] of Object.entries(pages)) {
      const [category, slug] = key.split('/');
      const entry = { name: page.name, href: entityHref(category, slug)!, label: ENTITY_KIND_LABELS[ENTITY_KINDS[category]] };
      for (const [id, count] of page.books) {
        let entries = byBook.get(id);
        if (!entries) byBook.set(id, entries = []);
        entries.push([entry, count]);
      }
    }
  }
  const counts = new Map<Entry, number>();
  for (const id of new Set(ids)) {
    for (const [entry, count] of byBook.get(id) ?? []) counts.set(entry, (counts.get(entry) ?? 0) + count);
  }
  return ranked(counts);
}

/** Prefer the longest directory name at each position. Never join separate fields. */
export function memorialEntities(fields: string[]) {
  const root = index ??= directory();
  const counts = new Map<Entry, number>();
  for (const field of fields) {
    const tokens = words(field);
    for (let i = 0; i < tokens.length; i++) {
      let node = root;
      let match: Entry | undefined;
      const start = i;
      for (let j = i; j < tokens.length; j++) {
        const next = node.children.get(tokens[j].toLowerCase());
        if (!next) break;
        node = next;
        if (node.entry && (j > start || /^[\p{Lu}\d]/u.test(tokens[start]))) {
          match = node.entry;
          i = j;
        }
      }
      if (match) counts.set(match, (counts.get(match) ?? 0) + 1);
    }
  }
  return ranked(counts);
}

function ranked(counts: Map<Entry, number>) {
  return Object.values(ENTITY_KIND_LABELS).map(label => ({
    label,
    entries: [...counts].filter(([entry]) => entry.label === label).sort((a, b) => b[1] - a[1]).slice(0, 5),
  })).filter(group => group.entries.length);
}
