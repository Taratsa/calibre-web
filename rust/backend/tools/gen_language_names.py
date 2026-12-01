"""Write `src/language_names.tsv` from the Rust-local ISO 639-2 data.

The book editor saves a language by its NAME in the editor's locale, so the suggestions in `src/suggest.rs` must offer
exactly those names. Rerun from `rust/backend` when `tools/iso_language_names.py` changes.
"""

import pathlib

root = pathlib.Path(__file__).resolve().parents[1]
namespace: dict = {}
exec((root / "tools" / "iso_language_names.py").read_text(encoding="utf-8"), namespace)
names = namespace["LANGUAGE_NAMES"]

lines = []
for locale in sorted(names):
    for code, name in sorted(names[locale].items()):
        assert "\t" not in name and "\n" not in name, (locale, code, name)
        lines.append(f"{locale}\t{code}\t{name}")
out = pathlib.Path(__file__).resolve().parents[1] / "src/language_names.tsv"
out.write_text("\n".join(lines) + "\n", encoding="utf-8")
print(f"{len(names)} locales, {len(lines)} names -> {out} ({out.stat().st_size} bytes)")
