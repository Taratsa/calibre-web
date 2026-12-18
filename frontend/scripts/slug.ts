/**
 * URL slugs shared by the seed scripts. `slugBase` is the one implementation: the book slugs, the legacy aliases and
 * the entity pages must turn a name into a URL the same way, or a name links differently from page to page.
 */

const TRANSLITERATIONS: Record<string, string> = {
  ı: "i",
  ł: "l",
  đ: "d",
  ð: "d",
  þ: "th",
  ß: "ss",
  æ: "ae",
  œ: "oe",
  ø: "o",
  ħ: "h",
  ŋ: "n",
  ƒ: "f",
  ə: "e",
};

/** Lower-case ASCII words joined by single dashes; `fallback` when nothing usable is left. */
export function slugBase(value: string, fallback = "book"): string {
  let normalized = value
    .normalize("NFKD")
    .replace(/[\u0300-\u036f]/g, "")
    .toLowerCase();
  normalized = [...normalized].map((char) => TRANSLITERATIONS[char] || char).join("");
  return normalized.replace(/[^a-z0-9]+/g, "-").replace(/^-+|-+$/g, "") || fallback;
}
