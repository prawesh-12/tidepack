# Changelog

All notable changes to Tidepack are documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.1.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).
Before 1.0, a minor bump may change on-disk formats, but only with a
migration: old stores always open. The sync protocol version is
independent of the tool version; two builds with the same protocol
version interoperate.

## [Unreleased]

## [0.2.0] - 2026-12-08

### Added

- First public build of Tidepack: encrypted local snapshots of a
  workspace (files, chosen ignored folders and `.git`), restore with
  diffs, and copy-on-write forks for parallel agents.
- Push and pull over `ssh://`, `file://` and `s3://` remotes with
  owner fencing and side refs, so two machines can share one
  workspace without silently overwriting each other.
- A push-time secret scan that blocks credential-shaped content from
  leaving the machine (exit 5, redacted findings).
- Agent session capture for Claude Code and Codex, handoff/resume
  between machines with sessions placed and working-folder fields
  rewritten, and per-turn automatic snapshots from agent hooks
  (`tidepack hooks install`, `snap --hook`; always exits 0, prints
  nothing on stdout).
- `tidepack gc` with retention pruning, grace-period sweeps, local
  repacking and client-driven remote garbage collection; `tidepack
  rekey` rewrites retained history under a new master key.
- `tidepack shell-init` prints the `tp` alias snippet only when `tp`
  is still free.
- Benchmarks: workload timings against rsync/restic, storage-engine
  comparison, security-cost measurements and a dedupe-threshold study
  under `bench/results/`.

### Security

- Encryption is always on; object ids and chunk boundaries are keyed;
  remotes are untrusted storage and `serve` never holds a key.
- Every object is authenticated and checked against its id on read.
