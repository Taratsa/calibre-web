import { describe, expect, test } from "bun:test";
import { renderBody } from "~/data/clippings";

// Clipping bodies can be pasted from OCR or third-party pages and are injected with set:html.
describe("renderBody", () => {
  test("escapes raw HTML, both block and inline", () => {
    const html = renderBody("<script>alert(1)</script>\n\nteks <img src=x onerror=alert(1)>");
    expect(html).not.toMatch(/<(script|img)/);
    expect(html).toContain("&lt;script&gt;");
    expect(html).toContain("&lt;img src=x onerror=alert(1)&gt;");
  });

  test.each([
    "[x](javascript:alert(1))",
    "[x](JaVaScRiPt:alert(1))",
    "[x](&#106;avascript:alert(1))",
    "[x](vbscript:msgbox)",
    "[x](data:text/html,hai)",
    "![x](data:text/html,hai)",
    "<javascript:alert(1)>",
    "[r]\n\n[r]: javascript:alert(1)",
  ])("never emits a dangerous URL for %j", (source) => {
    expect(renderBody(source)).not.toMatch(/<(a|img)\b/);
  });

  test("keeps line breaks, leaves bare URLs as text and hardens real links", () => {
    expect(renderBody("satu\nhttp://example.org")).toBe("<p>satu<br>\nhttp://example.org</p>\n");
    expect(renderBody("[a](https://example.org)")).toContain(
      'rel="noopener noreferrer nofollow" target="_blank"',
    );
  });
});
