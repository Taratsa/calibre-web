#!/usr/bin/env python3
"""Write `src/locale_names.tsv`: the UI languages Flask offers, `value<TAB>display name`.

Runs inside the app image, where Babel knows the installed catalogs (the same list `get_available_locale()` returns):

    docker exec -i calibre-web-automated python3 /app/calibre-web/rust/backend/tools/gen_locale_names.py > \
        rust/backend/src/locale_names.tsv

Rerun when `cps/translations` changes. The Rust page applies Jinja's `capitalize` itself ("Português (Brasil)" becomes
"Português (brasil)"), so the table keeps Babel's own spelling.
"""

import sys

sys.path.insert(0, "/app/calibre-web")

from cps import cli_param  # noqa: E402

# `CliParameter` does not declare these, but the app reads them at import time.
for name, value in (
    ("gd_path", "/config/gdrive"),
    ("db_path", "/config/app.db"),
    ("settings_path", "/config"),
):
    setattr(cli_param, name, value)

from cps import create_app  # noqa: E402

app = create_app()
with app.app_context():
    from cps.cw_babel import get_available_locale

    for locale in get_available_locale():
        print(f"{locale}\t{locale.display_name}")  # type: ignore[reportUnknownMemberType]
