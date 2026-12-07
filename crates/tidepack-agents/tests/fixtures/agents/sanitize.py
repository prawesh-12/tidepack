#!/usr/bin/env python3
"""Sanitise a real agent session transcript into a fixture.

Usage: sanitize.py <real-workspace-path> <in.jsonl> > <out.jsonl>

Every occurrence of the real workspace path becomes /home/alice/ws, and
the string values of message/content/text fields become "lorem".
Session ids are left as they are; invent fresh ones by hand when
committing a fixture (the committed fixtures use made-up ids).
"""

import json
import sys


def scrub(value, real):
    if isinstance(value, str):
        return value.replace(real, "/home/alice/ws")
    if isinstance(value, list):
        return [scrub(item, real) for item in value]
    if isinstance(value, dict):
        out = {}
        for key, item in value.items():
            if key in ("message", "content", "text") and isinstance(item, str):
                out[key] = "lorem"
            elif key in ("message",) and isinstance(item, dict):
                inner = dict(item)
                for sub in ("content", "text"):
                    if isinstance(inner.get(sub), str):
                        inner[sub] = "lorem"
                out[key] = scrub(inner, real)
            else:
                out[key] = scrub(item, real)
        return out
    return value


def main():
    real, source = sys.argv[1], sys.argv[2]
    with open(source, encoding="utf-8") as handle:
        for line in handle:
            line = line.rstrip("\n")
            try:
                value = json.loads(line)
            except ValueError:
                sys.stdout.write(line.replace(real, "/home/alice/ws") + "\n")
                continue
            sys.stdout.write(json.dumps(scrub(value, real)) + "\n")


if __name__ == "__main__":
    main()
