"""Generate compact Python-vs-Rust OCR layout parity cases.

This file imports cps/ocr_layout.py directly so importing the cps package is unnecessary.
"""
from __future__ import annotations

import importlib.util
import json
import random
import sys
from pathlib import Path

ROOT = Path(__file__).resolve().parents[4]
SOURCE = ROOT / "cps" / "ocr_layout.py"
SPEC = importlib.util.spec_from_file_location("ocr_layout_fixture", SOURCE)
assert SPEC and SPEC.loader
OCR = importlib.util.module_from_spec(SPEC)
sys.modules[SPEC.name] = OCR
SPEC.loader.exec_module(OCR)

RNG = random.Random(0xC0FFEE)
WORDS = [
    "The river remembers every name in the valley.",
    "pem- berontakan membawa perubahan yang panjang.",
    "Pemeriksaan dilakukan dengan teliti.",
    "العربية والكتاب في الصفحة التالية.",
    "中文文本连接到下一页。",
    "Indonesia: kemampuan membaca dan menulis.",
    "Roman numeral XLII and digit ٤٢.",
    "A sentence with <tags> & \"quotes\" and apostrophes.",
]
CLASSES = [
    "text",
    "text",
    "paragraph_title",
    "doc_title",
    "footnote",
    "figure_title",
    "vision_footnote",
    "image",
    "table",
    "header",
    "footer",
    "number",
    "aside_text",
]


def point_box(top: float, left: float = 30.0, width: float = 300.0, height: float = 35.0):
    return [[left, top], [left + width, top], [left + width, top + height], [left, top + height]]


def block(class_name: object, content: object, top: float, order: object, *, layout_id: object = None, box=True):
    value = {"class": class_name, "content": content, "order_index": order}
    if box:
        value["bounding_box"] = point_box(top)
    if layout_id is not None:
        value["layout_id"] = layout_id
    return value


def make_case(case_number: int) -> dict:
    page_count = 5 + RNG.randrange(6) if case_number % 3 == 0 else 2 + RNG.randrange(5)
    pages: dict[int, dict] = {}
    running = "A Running Header for Chapter Seven"
    for page_index in range(page_count):
        height = 1000 if case_number % 11 else "1000.0"
        if case_number % 7 == 0 and page_index == page_count - 1:
            pages[page_index] = {
                "height": height,
                "blocks": [],
                "results": [
                    {"text": "  Raw OCR line one.  "},
                    {"text": "العربية ٤٢"},
                    {"text": None},
                    "ignored",
                ],
            }
            continue
        blocks = []
        order = 0
        if page_count >= 5:
            blocks.append(block("header", running, 45, order))
            order += 1
        if page_index == 0:
            blocks.append(block("doc_title", "Chapter Seven: The Long Road", 180, order))
            order += 1
        elif page_index == 2:
            blocks.append(block("paragraph_title", "a lowercase model mistake", 180, order))
            order += 1
        elif page_index == 3:
            blocks.append(block("paragraph_title", "SECTION Ⅻ", 180, order))
            order += 1
        body = WORDS[(case_number + page_index) % len(WORDS)]
        if case_number % 5 == 0 and page_index == 1:
            body = "The paragraph continues across a page break and remains unfinished"
        if case_number % 5 == 0 and page_index == 2:
            body = "in a lower-case continuation after the break."
        content: object = body
        if case_number % 17 == 0 and page_index == 1:
            content = ["list", 7, None]
        elif case_number % 19 == 0 and page_index == 1:
            content = {"a": "value", "z": 2}
        elif case_number % 23 == 0 and page_index == 1:
            content = True
        elif case_number % 29 == 0 and page_index == 1:
            content = None
        blocks.append(block("text", content, 260, order, box=case_number % 31 != 0))
        order += 1
        if page_index == 1:
            blocks.append(block("footnote", "Done. 12 This note has two parts.", 600, order))
            order += 1
            blocks.append(block("figure_title", "Figure 2 — a caption", 700, order))
            order += 1
        if page_index == 0 and case_number % 2 == 0:
            table_id = f"t{case_number}"
            tables = [{
                "layout_id": table_id,
                "html": "<html><body><table><tr><td>A &amp; B</td></tr></table></body></html>",
                "bounding_box": point_box(430, left=20, width=500, height=130),
            }]
            blocks.append(block("table", "ignored table block text", 430, order, layout_id=table_id))
            order += 1
            blocks.append(block("text", "inside the table should disappear", 450, order))
        else:
            tables = []
        if case_number % 13 == 0:
            blocks.append(block("image", "credit", 800, order))
            order += 1
        if case_number % 37 == 0:
            blocks.append(block("number", "٤٢", 900, order))
        pages[page_index] = {"height": height, "blocks": blocks, "tables": tables}
    expected = OCR.build_document_html(pages)
    return {"pages": {str(index): page for index, page in pages.items()}, "expected": expected}


def main() -> None:
    cases = [make_case(index) for index in range(320)]
    destination = Path(__file__).with_name("ocr_layout_cases.json")
    destination.write_text(json.dumps(cases, ensure_ascii=False, separators=(",", ":")) + "\n", encoding="utf-8")
    print(f"wrote {len(cases)} cases to {destination} ({destination.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
