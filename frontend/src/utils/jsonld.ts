/**
 * A JSON-LD block is raw text inside `<script>`: `JSON.stringify` does not escape `<`, so a title containing
 * `</script><img …>` would close the element and inject markup. Escape the characters that end a script element
 * (and the two JavaScript line separators) before handing the string to `set:html`.
 */
export function jsonLdText(value: unknown): string {
  return JSON.stringify(value)
    .replace(/</g, '\\u003c')
    .replace(/>/g, '\\u003e')
    .replace(/&/g, '\\u0026')
    .replace(/\u2028/g, '\\u2028')
    .replace(/\u2029/g, '\\u2029')
}
