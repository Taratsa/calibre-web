import { formatDateLabel, publishedDate, reliablePubdate } from "./pubdate";

describe("publication date labels", () => {
  test("formats a reliable full date for search metadata", () => {
    expect(publishedDate({ pubdate: "1927-12-31", timestamp: "2026-12-18" })).toMatchObject({
      iso: "1927-12-31",
      label: expect.stringMatching(/1927/),
    });
    expect(formatDateLabel("2026-08-19T17:49:42")).toEqual({
      iso: "2026-08-19",
      label: expect.stringMatching(/2026/),
    });
  });

  test("hides Calibre import-date placeholders and unusable values", () => {
    expect(publishedDate({ pubdate: "2026-12-01", timestamp: "2026-12-18" })).toBeNull();
    expect(publishedDate({ pubdate: "0101-01-01", timestamp: "2026-12-18" })).toBeNull();
    expect(publishedDate({ pubdate: null, timestamp: "2026-12-18" })).toBeNull();
    expect(formatDateLabel("")).toBeNull();
    expect(formatDateLabel("tahun 1950")).toBeNull();
  });

  test("keeps year-only and missing-timestamp values usable", () => {
    expect(reliablePubdate({ pubdate: "1950-08-17", timestamp: null })).toBe("1950-08-17");
    expect(formatDateLabel("1959")).toEqual({ iso: "1959", label: "1959" });
  });
});
