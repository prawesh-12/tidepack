"""Check local file destinations in tracked Markdown, without contacting websites."""

import os
import subprocess
from pathlib import Path
from urllib.parse import unquote, urlsplit

from markdown_it import MarkdownIt


def broken_links(source, parser):
    for block in parser.parse(source.read_text(encoding="utf-8")):
        for token in block.children or ():
            if token.type not in {"image", "link_open"}:
                continue
            href = token.attrGet("src" if token.type == "image" else "href")
            url = urlsplit(href)
            if url.scheme or url.netloc or not url.path:
                continue
            path = Path(unquote(url.path))
            destination = Path(*path.parts[1:]) if path.is_absolute() else source.parent / path
            if not destination.exists():
                yield f"{source}:{block.map[0] + 1}: missing {href}"


if __name__ == "__main__":
    parser = MarkdownIt("commonmark").enable("table")
    tracked = subprocess.check_output(["git", "ls-files", "-z", "--", "*.md"])
    errors = []
    # Each publishable crate symlinks its README to the workspace README.
    sources = {
        Path(os.fsdecode(name)).resolve().relative_to(Path.cwd())
        for name in tracked.split(b"\0")
        if name
    }
    for source in sorted(sources):
        errors.extend(broken_links(source, parser))
    if errors:
        raise SystemExit("\n".join(errors))
