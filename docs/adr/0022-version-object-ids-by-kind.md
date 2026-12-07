# 0022. Include object kind in new repository IDs

- **Status:** Accepted
- **Date:** 2026-12-07
- **Supersedes:** The ID input in ADR 0003 for new repositories.

## Context

The index, pack inventory and transfer protocol identify an object by its 32-byte ID. File data can contain the canonical encoding of a tree or snapshot. Both objects must be independently retrievable.

## Options considered

Indexing by a pair of kind and ID would require changing every reference and lookup. Including the kind in the keyed hash keeps a single fixed-width name throughout the graph.

## Decision

Use the authenticated key-file version to select one ID algorithm throughout a repository. Version 1 uses keyed BLAKE3 on the plaintext. Version 2 prefixes the plaintext with the existing one-byte object kind. New repositories use version 2. Adding a recipient preserves the repository version. Older clients reject version 2 when unlocking its key file.

## Consequences

Existing repositories and backups keep their IDs and keys. Conversion requires rewriting referenced IDs recursively. An explicit local upgrade copies history to a new repository, verifies it with a freshly opened key file, then durably switches the checkout. The source remains available. Remotes require a separate backup of the new repository.
