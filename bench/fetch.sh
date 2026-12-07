#!/usr/bin/env bash
# Fetch and build the benchmark workspaces listed in workloads.toml.
#
# Idempotent: a workload with a .fetched marker is skipped, so re-running this
# script does nothing. The heavy build folders (node_modules, target, .venv)
# live under bench/work/, which is git-ignored.
set -euo pipefail

cd "$(dirname "$0")/.."

python3 - "$@" <<'PY'
import json
import pathlib
import shlex
import subprocess
import sys
import tomllib

root = pathlib.Path.cwd()
work_root = root / "bench" / "work"
work_root.mkdir(parents=True, exist_ok=True)
data = tomllib.loads((root / "bench" / "workloads.toml").read_text())

only = None
args = sys.argv[1:]
if args[:1] == ["--only"] and len(args) >= 2:
    only = args[1]

def run(cmd, cwd, stdin=None):
    print(f"$ {cmd}  (in {cwd})", flush=True)
    subprocess.run(cmd, cwd=cwd, shell=True, check=True, stdin=stdin)

def marker(dest):
    return dest / ".fetched"

def fetch_git(w, dest):
    if not (dest / ".git").is_dir():
        run(f"git clone {shlex.quote(w['repo'])} {shlex.quote(str(dest))}", root)
    run(f"git fetch --quiet origin {w['commit']}", dest)
    run(f"git checkout --quiet {w['commit']}", dest)

def fetch_next_app(w, dest):
    # create-next-app wants to create the folder itself; a pre-made
    # empty folder makes it produce nothing.
    if dest.is_dir() and not any(dest.iterdir()):
        dest.rmdir()
    if not (dest / "package.json").is_file():
        # Every prompt answered by a flag (and stdin closed), so this
        # never blocks waiting for a terminal.
        run(
            f"npx --yes create-next-app@{w['version']} {shlex.quote(str(dest))}"
            " --ts --eslint --tailwind --src-dir --app --turbopack"
            f" --import-alias {shlex.quote('@/*')} --use-npm",
            root,
            stdin=subprocess.DEVNULL,
        )

for w in data.get("workload", []):
    name = w["name"]
    if only and name != only:
        continue
    dest = work_root / name
    if marker(dest).is_file():
        print(f"skip {name}: already fetched", flush=True)
        continue

    dest.mkdir(parents=True, exist_ok=True)
    kind = w["kind"]
    if kind == "git":
        fetch_git(w, dest)
    elif kind == "next-app":
        fetch_next_app(w, dest)
    else:
        raise SystemExit(f"unknown workload kind {kind!r} for {name}")

    run(w["build"], dest)
    marker(dest).write_text(json.dumps({"name": name, "pin": w.get("commit", w.get("version"))}, indent=2) + "\n")
    print(f"ready {name}", flush=True)
PY
