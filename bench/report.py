#!/usr/bin/env python3
"""Turn bench/run.sh output into the Markdown results file.

Reads hyperfine JSON (schema 1 and 2) from bench/results/raw/, the
per-workload side measurements in bench/work/measurements-*.json, the
bench binary's JSON modes from the same raw directory, and the optional
threshold study jsonl. Writes bench/results/<date>-<machine>.md plus a
combined <date>-<machine>.json next to it.

Machine details come from /proc, /etc/os-release, lsblk and df, so the
file is honest about where the numbers were taken. The closing
"where Tidepack loses" section lists the gaps the tables themselves
prove; extend its prose by hand after a run (the numbers regenerate,
the explanation is a human's).
"""

import json
import os
import pathlib
import platform
import statistics
import subprocess
import sys

ROOT = pathlib.Path(__file__).resolve().parent.parent
RAW = ROOT / "bench" / "results" / "raw"
WORK = ROOT / "bench" / "work"
RESULTS = ROOT / "bench" / "results"


def run_text(cmd):
    try:
        return subprocess.run(cmd, capture_output=True, text=True, timeout=30).stdout.strip()
    except Exception:
        return ""


def machine_details():
    cpu = ""
    for line in pathlib.Path("/proc/cpuinfo").read_text().splitlines():
        if line.startswith("model name"):
            cpu = line.split(":", 1)[1].strip()
            break
    mem_line = next(
        (l for l in pathlib.Path("/proc/meminfo").read_text().splitlines() if l.startswith("MemTotal")),
        "",
    )
    mem_gb = ""
    if mem_line:
        mem_gb = f"{int(mem_line.split()[1]) / 1024 / 1024:.1f} GiB"
    fs_line = run_text(["df", "-T", str(ROOT)]).splitlines()
    fs = fs_line[1].split()[1] if len(fs_line) > 1 else ""
    disk_first = ""
    if len(fs_line) > 1:
        source = fs_line[1].split()[0]
        # /dev/nvme0n1p2 -> /dev/nvme0n1 ; /dev/sda1 -> /dev/sda
        base = source
        if "nvme" in base and "p" in base:
            base = base.rsplit("p", 1)[0]
        elif base[-1:].isdigit():
            base = base.rstrip("0123456789")
        for row in run_text(["lsblk", "-d", "-n", "-o", "NAME,MODEL,SIZE,TRAN"]).splitlines():
            parts = row.split()
            if parts and parts[0] == base.rsplit("/", 1)[-1]:
                disk_first = row.strip()
                break
    power = "unknown"
    for ac in sorted(pathlib.Path("/sys/class/power_supply").glob("AC*/online")):
        power = "plugged in (AC online)" if ac.read_text().strip() == "1" else "on battery"
        break
    os_pretty = platform.platform()
    for line in pathlib.Path("/etc/os-release").read_text().splitlines():
        if line.startswith("PRETTY_NAME="):
            os_pretty = line.split("=", 1)[1].strip().strip('"')
            break
    return {
        "CPU": f"{cpu} ({os.cpu_count()} threads)",
        "RAM": mem_gb,
        "Disk": disk_first,
        "Filesystem (repo)": fs,
        "OS": os_pretty,
        "Kernel": platform.release(),
        "Power": power,
    }


def hf_median_ms(path):
    """Median wall time in ms from a hyperfine JSON export (schema 1 or 2)."""
    if not path.is_file():
        return None
    data = json.loads(path.read_text())
    times = []
    if "results" in data:  # schema 2
        for bench in data["results"]:
            for m in bench.get("measurements", []):
                twc = m.get("time_wall_clock") or {}
                if "value" in twc:
                    unit = twc.get("unit", "second")
                    times.append(twc["value"] * (1000.0 if unit == "second" else 1.0))
    else:  # schema 1
        for bench in data.get("benchmarks", []):
            times.extend(t * 1000.0 for t in bench.get("times", []))
    if not times:
        return None
    return statistics.median(times)


def fmt_ms(ms):
    if ms is None:
        return "not measured"
    return f"{ms:,.0f} ms" if ms >= 100 else f"{ms:.1f} ms"


def fmt_bytes(n):
    if n is None:
        return "not measured"
    for unit in ("B", "KiB", "MiB", "GiB"):
        if n < 1024 or unit == "GiB":
            return f"{n:,.0f} {unit}" if unit == "B" else f"{n:.1f} {unit}"
        n /= 1024
    return f"{n:.1f} GiB"


def load_json(path, default=None):
    if path.is_file():
        return json.loads(path.read_text())
    return default


def main():
    date = run_text(["date", "+%Y-%m-%d"]) or "undated"
    machine = "".join(c if c.isalnum() or c in "-_" else "-" for c in platform.node().lower())
    machine = machine.strip("-") or "unknown"
    meta = load_json(WORK / "measurements-meta.json", {})
    details = machine_details()

    workloads = {}
    for path in sorted(WORK.glob("measurements-*.json")):
        if path.name == "measurements-meta.json":
            continue
        data = json.loads(path.read_text())
        workloads[data["workload"]] = data

    def med(workload, section):
        return hf_median_ms(RAW / f"{workload}-{section}.json")

    lines = []
    lines.append(f"# Benchmark results ({date}, {machine})")
    lines.append("")
    lines.append("Measured with `bench/run.sh` (hyperfine timings, warm cache) and")
    lines.append("`bench/engine` (storage engines, chunker speed, security costs).")
    lines.append("Raw numbers: the JSON files in `raw/` next to this file, merged into")
    lines.append(f"`{date}-{machine}.json`.")
    lines.append("")
    lines.append("## Machine")
    lines.append("")
    for key, value in details.items():
        lines.append(f"- **{key}:** {value}")
    for key, label in [
        ("tidepack_version", "Tidepack"),
        ("tidepack_commit", "Tidepack commit"),
        ("hyperfine", "hyperfine"),
        ("rsync", "rsync"),
        ("restic", "restic"),
        ("git", "git"),
        ("rustc", "rustc"),
    ]:
        if meta.get(key):
            lines.append(f"- **{label}:** {meta[key]}")

    lines.append("")

    # Workload timings table.
    lines.append("## Workload timings (hyperfine medians)")
    lines.append("")
    lines.append("| Workload | First snap | Next snap (1 file) | Hook snap | Restore to empty | Fork | git worktree | cp -r |")
    lines.append("|---|---|---|---|---|---|---|---|")
    for name in ("rust", "python", "nextjs"):
        if name not in workloads and med(name, "first-snap") is None:
            continue
        lines.append(
            "| {} | {} | {} | {} | {} | {} | {} | {} |".format(
                name,
                fmt_ms(med(name, "first-snap")),
                fmt_ms(med(name, "next-snap")),
                fmt_ms(med(name, "hook-snap")),
                fmt_ms(med(name, "restore")),
                fmt_ms(med(name, "fork")),
                fmt_ms(med(name, "worktree")),
                fmt_ms(med(name, "cp")),
            )
        )
    lines.append("")
    lines.append("Hook budget (plan 22): under 300 ms warm on the `rust` workload.")
    rust_hook = med("rust", "hook-snap")
    if rust_hook is not None:
        lines.append(f"Measured rust hook snap: **{fmt_ms(rust_hook)}**. {'Within' if rust_hook < 300 else 'Over'} the 300 ms budget.")
    lines.append("")

    # Comparisons.
    lines.append("## Comparisons (same folder, competitor defaults)")
    lines.append("")
    lines.append("| Workload | rsync first | rsync second | restic first | restic second | Tidepack push first | Tidepack push second |")
    lines.append("|---|---|---|---|---|---|---|")
    for name, w in workloads.items():
        lines.append(
            "| {} | {} | {} | {} | {} | {} | {} |".format(
                name,
                fmt_ms(med(name, "rsync-first")),
                fmt_ms(med(name, "rsync-second")),
                fmt_ms(med(name, "restic-first")),
                fmt_ms(med(name, "restic-second")),
                fmt_bytes(w.get("push_first_bytes")),
                fmt_bytes(w.get("push_second_bytes")),
            )
        )
    lines.append("")
    lines.append("Transfer bytes, first and second run (1 file changed between):")
    lines.append("")
    lines.append("| Workload | Tidepack push 1 | Tidepack push 2 | rsync 1 | rsync 2 |")
    lines.append("|---|---|---|---|---|")
    for name, w in workloads.items():
        lines.append(
            "| {} | {} | {} | {} | {} |".format(
                name,
                fmt_bytes(w.get("push_first_bytes")),
                fmt_bytes(w.get("push_second_bytes")),
                fmt_bytes(w.get("rsync_first_bytes")),
                fmt_bytes(w.get("rsync_second_bytes")),
            )
        )
    lines.append("")

    # Sizes.
    lines.append("## Sizes")
    lines.append("")
    lines.append("| Workload | Store | Workspace folder | Store / folder |")
    lines.append("|---|---|---|---|")
    for name, w in workloads.items():
        sb, wb = w.get("store_bytes"), w.get("workspace_bytes")
        ratio = f"{sb / wb:.2f}" if sb and wb else "not measured"
        lines.append(f"| {name} | {fmt_bytes(sb)} | {fmt_bytes(wb)} | {ratio} |")
    lines.append("")
    lines.append("Store size is the whole store home (all snapshots kept so far in that")
    lines.append("bench store) after the setup snap and push, not one snapshot.")
    lines.append("")

    # Budget checks from the plan's Tests table.
    lines.append("## Budget checks")
    lines.append("")
    for name, w in workloads.items():
        pct = w.get("push_second_pct")
        verdict = "within" if pct is not None and pct < 5 else "OVER"
        lines.append(f"- Second push bytes < 5% of first ({name}): {pct:.3f}%. {'Within' if pct is not None and pct < 5 else 'Over'} budget." if pct is not None else f"- Second push bytes ({name}): not measured.")
    rebuild = hf_median_ms(RAW / "rust-hook-rebuild.json")
    if rebuild is not None:
        lines.append(f"- Hook snap after a 100 MB binary rewrite (rust): {fmt_ms(rebuild)}. Recorded, no budget (plan 22).")
    rescan = hf_median_ms(RAW / "rescan.json")
    if rescan is not None:
        lines.append(f"- Rescan of 100,000 unchanged files (no-change snap): {fmt_ms(rescan)}. {'Within' if rescan < 1500 else 'Over'} the 1.5 s budget.")
    lines.append("")

    # Engine comparison.
    engine = load_json(RAW / "engine.json")
    if engine:
        a = engine["a_sqlite_blobs"]["median"]
        b = engine["b_packs"]["median"]
        lines.append("## Storage engines (§8.5 re-run in Rust, real disk)")
        lines.append("")
        lines.append(f"Workload: {engine['chunks']:,} chunks, average {engine['avg_chunk_bytes']:,.0f} bytes "
                     f"({fmt_bytes(engine['plaintext_bytes'])} plaintext), {engine['runs']} runs each, fresh directory per run.")
        lines.append("Engine A stores plaintext blobs in a `WITHOUT ROWID` SQLite table (WAL,")
        lines.append("`synchronous = FULL`, 1,000 rows per transaction). Engine B is the shipped")
        lines.append("store: objects compressed, sealed and appended to packs, index in SQLite,")
        lines.append("1,000 objects per write transaction.")
        lines.append("")
        lines.append("| Engine | Write | Random read | Sequential (pack) order | Size on disk |")
        lines.append("|---|---|---|---|---|")
        lines.append(f"| A: all in SQLite | {a['write_ms']:,.0f} ms | {a['random_read_ms']:,.0f} ms | {a['sequential_read_ms']:,.0f} ms | {fmt_bytes(a['disk_bytes'])} |")
        lines.append(f"| B: packs + SQLite index | {b['write_ms']:,.0f} ms | {b['random_read_ms']:,.0f} ms | {b['sequential_read_ms']:,.0f} ms | {fmt_bytes(b['disk_bytes'])} |")
        lines.append("")
        lines.append("For reference, the original Python run (design doc §8.5, 30 Nov 2026, tmpfs,")
        lines.append("SQLite 3.46, same workload): A write 2.18 s, random read 1.25 s, disk 509 MB")
        lines.append("(+28%); B write 0.20 s, random read 0.25 s, pack-order read 0.07 s, disk")
        lines.append("396 MB + index. Ours is the same workload on a real disk, so fsync costs")
        lines.append("are included in both engines here.")
        if b["write_ms"] < a["write_ms"]:
            lines.append("")
            lines.append(f"Packs write {a['write_ms'] / b['write_ms']:.1f}× faster than all-in-SQLite on this disk.")
        lines.append("")

    # Security costs.
    chunker = load_json(RAW / "chunker.json")
    padding = load_json(RAW / "padding.json")
    keyed = load_json(RAW / "keyed-id.json")
    if chunker or padding or keyed:
        lines.append("## The cost of security")
        lines.append("")
        if chunker:
            lines.append(f"- Keyed Chk-PHTE chunker: **{chunker['phte_mbps_per_core']:.0f} MB/s per core** "
                         f"({chunker['phte_chunks_per_run'][0]} chunks over {fmt_bytes(chunker['bytes'])}).")
            lines.append(f"- FastCDC v2020 (bench-only baseline, same min/avg/max shape): {chunker['fastcdc_mbps_per_core']:.0f} MB/s per core.")
            lines.append(f"- Keyed chunker budget: at least 70 MB/s. {'Within' if chunker['phte_mbps_per_core'] >= 70 else 'Under'} budget. "
                         "The gap is the price of keyed boundaries (AES + field arithmetic per position); "
                         "small files skip the chunker entirely.")
            lines.append("")
        if padding:
            lines.append(f"- Sealing + Padmé padding overhead on incompressible chunks: **{padding['overhead_pct']:.1f}%** "
                         f"of plaintext ({fmt_bytes(padding['plain_bytes'])} to {fmt_bytes(padding['stored_bytes'])}). "
                         "Bound is 12%; small objects carry the fixed seal overhead, large ones the padding rule.")
            lines.append("")
        if keyed:
            lines.append(f"- Object ids at {keyed['size_bytes']} bytes: keyed_hash {keyed['keyed_ns_per_op']:,.0f} ns/op vs plain hash {keyed['plain_ns_per_op']:,.0f} ns/op.")
            lines.append("")

    # Threshold study.
    tpath = WORK / "threshold-results.jsonl"
    if tpath.is_file():
        rows = [json.loads(l) for l in tpath.read_text().splitlines() if l.strip()]
        by_label = {}
        for r in rows:
            by_label.setdefault(r.get("params_label", "?"), []).append(r)
        lines.append("## Dedupe threshold study (ripgrep release tags)")
        lines.append("")
        lines.append("Each tag was built and snapped (sources + `target/`) under three")
        lines.append("chunk-parameter sets. `stored` sums sealed entry bytes (no tree objects);")
        lines.append("wall time is the bench walk + chunk + store; chunker time is the")
        lines.append("chunking pass alone. Files at or under `small_file_max` skip the chunker.")
        lines.append("")
        lines.append("| Parameters (small_file_max / min_len+lambda) | Tags | Stored entries (sum) | Chunks (sum) | Wall (sum) | Chunker (sum) | meta.db (avg) |")
        lines.append("|---|---|---|---|---|---|---|")
        for label, rs in by_label.items():
            lines.append(
                "| {} | {} | {} | {:,} | {:.0f} s | {:.0f} s | {} |".format(
                    label,
                    len(rs),
                    f"{sum(r['stored_entry_bytes'] for r in rs) / 1048576:,.0f} MiB",
                    sum(r["chunks"] for r in rs),
                    sum(r["wall_ms"] for r in rs) / 1000,
                    sum(r["chunker_ms"] for r in rs) / 1000,
                    fmt_bytes(statistics.mean([r["meta_db_bytes"] for r in rs])),
                )
            )
        lines.append("")

    # Where Tidepack loses, computed from the tables above.
    lines.append("## Where Tidepack loses, and why")
    lines.append("")
    computed = []
    if chunker:
        ratio = chunker["fastcdc_mbps_per_core"] / chunker["phte_mbps_per_core"]
        computed.append(f"- Chunking big files is ~{ratio:.0f}× slower than FastCDC "
                        f"({chunker['phte_mbps_per_core']:.0f} vs {chunker['fastcdc_mbps_per_core']:.0f} MB/s per core): "
                        "keyed boundaries cost AES + field arithmetic at every position. "
                        "Files up to 1 MiB skip the chunker, so ordinary source snaps barely notice.")
    if engine:
        a, b = engine["a_sqlite_blobs"]["median"], engine["b_packs"]["median"]
        if b["random_read_ms"] > a["random_read_ms"]:
            computed.append(f"- Random reads are slower than raw SQLite blobs "
                            f"({b['random_read_ms']:,.0f} ms vs {a['random_read_ms']:,.0f} ms): every object is "
                            "decompressed, authenticated and hash-checked on read. Sequential pack order is the fast path.")
    for name in workloads:
        rf, tf = med(name, "restic-first"), med(name, "first-snap")
        if rf and tf and tf > rf:
            computed.append(f"- First snap on {name} ({fmt_ms(tf)}) is slower than restic's first backup ({fmt_ms(rf)}). "
                            "Tidepack seals and Padmé-pads every object and builds trees bottom-up; restic compresses only.")
        hk = med(name, "hook-snap")
        if name == "rust" and hk and hk >= 300:
            computed.append(f"- Hook snap on rust is {fmt_ms(hk)}, over the 300 ms budget: a busy store or a big "
                            "changed binary (target/) makes the turn snapshot wait. See the budget check above.")
    for name, w in workloads.items():
        if w.get("fork_target_bytes") and w.get("cp_target_bytes") and w["fork_target_bytes"] >= w["cp_target_bytes"] * 0.99:
            computed.append(f"- On this filesystem fork copies like `cp -r` ({name} target {fmt_bytes(w['fork_target_bytes'])}): "
                            "no reflinks on ext4, so a fork costs a full copy until the filesystem supports clones.")
            break
    if computed:
        lines.extend(computed)
    else:
        lines.append("- No measured gaps beyond the tables above on this run.")
    lines.append("")
    lines.append("_(This section is regenerated from the numbers each run; the prose")
    lines.append("explaining them is maintained by hand in the committed file.)_")
    lines.append("")

    out_md = RESULTS / f"{date}-{machine}.md"
    out_md.write_text("\n".join(lines))
    combined = {
        "date": date,
        "machine": machine,
        "machine_details": details,
        "versions": meta,
        "workloads": workloads,
        "medians_ms": {
            name: {
                section: med(name, section)
                for section in ("first-snap", "next-snap", "hook-snap", "restore", "fork", "worktree", "cp", "rsync-first", "rsync-second", "restic-first", "restic-second")
            }
            for name in ("rust", "python", "nextjs")
        },
        "rescan_ms": hf_median_ms(RAW / "rescan.json"),
        "engine": engine,
        "chunker": chunker,
        "padding": padding,
        "keyed_id": keyed,
    }
    out_json = RESULTS / f"{date}-{machine}.json"
    out_json.write_text(json.dumps(combined, indent=2) + "\n")
    print(f"wrote {out_md}")
    print(f"wrote {out_json}")


if __name__ == "__main__":
    main()
