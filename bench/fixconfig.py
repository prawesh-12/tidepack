#!/usr/bin/env python3
"""Rewrite the include/secrets values in a fresh .tidepack.toml template.

Usage: fixconfig.py <config path> <ignored-csv>
e.g. fixconfig.py .tidepack.toml '"node_modules", ".next"'

`init` writes a full template (every section present), so appending a
second [include] would be wrong; this replaces the empty defaults in
place, keeping the template's comments and order.
"""

import pathlib
import re
import sys

ALLOW = '["*.py", "*.rs", "*.tsx", "*.ts", "*.jsx", "*.js", "*.md", "*.json", "*.toml", "*.txt"]'


def main() -> None:
    path = pathlib.Path(sys.argv[1])
    ignored_csv = sys.argv[2]
    text = path.read_text()
    text, n1 = re.subn(r"^ignored = \[\]", f"ignored = [{ignored_csv}]", text, count=1, flags=re.M)
    text, n2 = re.subn(r"^allow = \[\]", f"allow = {ALLOW}", text, count=1, flags=re.M)
    if n1 != 1:
        raise SystemExit(f"fixconfig: expected one empty ignored in {path} (got {n1})")
    if n2 == 0:
        # The init template has no [secrets] section yet; append one.
        text = text.rstrip("\n") + f"\n\n[secrets]\nallow = {ALLOW}\n"
    path.write_text(text)


if __name__ == "__main__":
    main()
