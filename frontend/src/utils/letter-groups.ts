/** `[letter, items]` of an A–Z directory; `#` (anything that does not start with A–Z) comes first. */
export type LetterGroups<T> = [string, T[]][];

const cache = new WeakMap<readonly unknown[], LetterGroups<unknown>>();

/**
 * `items` grouped by the first letter of their label, each group in the order of `items`. Memoised by the array itself:
 * pass a process-lifetime snapshot that is never mutated.
 */
export function letterGroups<T>(items: readonly T[], label: (item: T) => string): LetterGroups<T> {
  let groups = cache.get(items) as LetterGroups<T> | undefined;
  if (!groups) {
    const byLetter = new Map<string, T[]>();
    for (const item of items) {
      const initial = label(item).trim().charAt(0).toUpperCase();
      const letter = /[A-Z]/.test(initial) ? initial : '#';
      const group = byLetter.get(letter);
      if (group) group.push(item);
      else byLetter.set(letter, [item]);
    }
    groups = [...byLetter].sort(([a], [b]) => (a === '#' ? -1 : b === '#' ? 1 : a.localeCompare(b)));
    cache.set(items, groups);
  }
  return groups;
}
