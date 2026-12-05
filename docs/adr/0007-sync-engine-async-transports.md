# 0007. Synchronous local engine, async transports

- **Status:** Accepted
- **Date:** 2026-11-30

## Context
Local work (walking folders, hashing, writing packs, SQLite) is CPU- and disk-bound. Network work (SSH pipes, S3 requests) waits on I/O and benefits from many requests in flight.

## Options considered
| Option | For | Against |
|---|---|---|
| Async everywhere | One model | SQLite and file I/O are blocking anyway; async storage code is harder to reason about and to crash-test |
| **Sync engine (threads, `rayon`, `crossbeam-channel`); async transports (`tokio`)** | Storage code stays simple; network code gets concurrency | A boundary between the two |
| Sync everywhere | Simplest | Pipelining many S3 requests with threads is clumsy |

## Decision
The local engine is synchronous. Only transports are async. They meet through `tokio::task::spawn_blocking`.

## Consequences
- Crash and property tests of the storage code need no async runtime.
- The `Remote` trait is async and used as `dyn Remote`, which needs the `async-trait` crate until native async trait methods support that.
