#!/usr/bin/env python3
"""Warn (never fail) when a nightly benchmark number regressed >1.5x.

Compares bench/results/ci/*.json (previous nightly commits) with the
fresh bench/results/<date>-<machine>.json from bench/report.py. Any
median more than 1.5x the previous nightly is appended to
$GITHUB_STEP_SUMMARY when set, and printed either way. CI machines are
noisy; humans decide what a warning means.
"""

import json
import pathlib
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
CI = ROOT / "bench" / "results" / "ci"


def load(path):
    return json.loads(path.read_text())


def main():
    fresh_files = sorted((ROOT / "bench" / "results").glob("????-??-??-*.json"), key=lambda p: p.name)
    if not fresh_files:
        print("nightly-compare: no fresh results file found")
        return 0
    fresh = load(fresh_files[-1])
    previous_files = sorted(CI.glob("????-??-??-*.json"), key=lambda p: p.name)
    warnings = []
    if not previous_files:
        warnings.append("No previous nightly results in bench/results/ci/ — no baseline to compare against.")
    else:
        prev = load(previous_files[-1])
        if prev.get("date") == fresh.get("date"):
            warnings.append("Previous nightly has the same date; skipping comparison.")
        else:
            fresh_m = fresh.get("medians_ms", {}).get("rust", {})
            prev_m = prev.get("medians_ms", {}).get("rust", {})
            for section, before in prev_m.items():
                now = fresh_m.get(section)
                if before and now and now > 1.5 * before:
                    warnings.append(
                        f"- rust `{section}`: {now:,.0f} ms vs previous nightly {before:,.0f} ms "
                        f"({now / before:.2f}x) — check for a slowdown."
                    )
            cur = fresh.get("workloads", {}).get("rust", {})
            old = prev.get("workloads", {}).get("rust", {})
            if cur.get("push_second_pct") and old.get("push_second_pct"):
                if cur["push_second_pct"] > 1.5 * old["push_second_pct"] and cur["push_second_pct"] >= 5:
                    warnings.append(
                        f"- rust second-push share {cur['push_second_pct']:.2f}% vs previous {old['push_second_pct']:.2f}% "
                        "and over the 5% budget."
                    )
    text = "## Nightly benchmark comparison\n\n"
    if warnings:
        text += "\n".join(warnings) + "\n"
    else:
        text += "No number regressed more than 1.5x versus the previous nightly.\n"
    print(text)
    summary_name = __import__("os").environ.get("GITHUB_STEP_SUMMARY", "")
    if summary_name:
        with pathlib.Path(summary_name).open("a") as fh:
            fh.write(text)
    return 0


if __name__ == "__main__":
    sys.exit(main())
