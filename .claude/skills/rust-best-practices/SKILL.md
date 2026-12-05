---
name: rust-best-practices
description: >
  Guide for writing idiomatic Rust code based on Apollo GraphQL's best practices handbook. Use this skill when:
  (1) writing new Rust code or functions,
  (2) reviewing or refactoring existing Rust code,
  (3) deciding between borrowing vs cloning or ownership patterns,
  (4) implementing error handling with Result types,
  (5) optimizing Rust code for performance,
  (6) writing tests or documentation for Rust projects.
license: MIT
compatibility: Rust 1.70+, Cargo
metadata:
  author: apollographql
  version: "1.1.1"
---

# Rust Best Practices

Apply these guidelines when writing or reviewing Rust code. Based on Apollo GraphQL's [Rust Best Practices Handbook](https://github.com/apollographql/rust-best-practices).

## Tidepack overrides

The repository's `CLAUDE.md`, the ADRs in `docs/adr/` and the current layer file in `extras/implementation/` (private; may be absent) win over this skill.
Where this handbook says otherwise, Tidepack does this:

- Tests: the layer file's **Tests** table lists the tests that should exist; every test also passes the
  `test-audit` skill's authoring gate. Extend an existing test or table before adding one. No
  one-assertion-per-test splitting, no doc tests, no test of a private helper when a public boundary
  already shows the behaviour. A table test with several rows is the normal shape.
- `insta` snapshots: only for byte and output contracts that are part of the interface (golden encodings,
  pack headers, `--json` output shapes, the merged hook JSON). Never to freeze internal values.
- Comments and docs: no `#![deny(missing_docs)]`; `///` only on items used from another module; private
  items get `//` only when the *why* isn't obvious. No `TODO` comments, no `todo!()` / `unimplemented!()`.
- Errors: `thiserror` in library crates, `anyhow` only in `tidepack-cli`; no `unwrap()` or `expect()` in
  library code outside tests.
- Lints: `cargo clippy --workspace --all-targets -- -D warnings` (the Stop hook runs it); prefer
  `#[expect(lint, reason = "…")]` over `#[allow(...)]`, and only with a real reason.
- Paths and file names are raw bytes (`Vec<u8>` / `&[u8]`), never `String`; that overrides the
  "`&str` over `String`" advice for anything that is a path.
- No `unsafe` anywhere (`#![forbid(unsafe_code)]`), so chapter 9's `unsafe` material is background only.

## Best Practices Reference

Read only the chapter that answers the question at hand; the Quick Reference below covers most work.

- [Chapter 1 - Coding Styles and Idioms](references/chapter_01.md): Borrowing vs cloning, Copy trait, Option/Result handling, iterators, comments, when to extract a function (duplication vs. wrong abstraction)
- [Chapter 2 - Clippy and Linting](references/chapter_02.md): Clippy configuration, important lints, workspace lint setup
- [Chapter 3 - Performance Mindset](references/chapter_03.md): Profiling, avoiding redundant clones, stack vs heap, zero-cost abstractions
- [Chapter 4 - Error Handling](references/chapter_04.md): Result vs panic, thiserror vs anyhow, error hierarchies
- [Chapter 5 - Automated Testing](references/chapter_05.md): Test naming (Tidepack overrides the rest, see above)
- [Chapter 6 - Generics and Dispatch](references/chapter_06.md): Static vs dynamic dispatch, trait objects
- [Chapter 7 - Type State Pattern](references/chapter_07.md): Compile-time state safety, when to use it
- [Chapter 8 - Comments vs Documentation](references/chapter_08.md): When to comment, doc comments, rustdoc
- [Chapter 9 - Understanding Pointers](references/chapter_09.md): Thread safety, Send/Sync, pointer types

## Quick Reference

### Borrowing & Ownership
- Prefer `&T` over `.clone()` unless ownership transfer is required
- Use `&str` over `String`, `&[T]` over `Vec<T>` in function parameters
- Small `Copy` types (≤24 bytes) can be passed by value
- Use `Cow<'_, T>` when ownership is ambiguous

### Error Handling
- Return `Result<T, E>` for fallible operations; avoid `panic!` in production
- Never use `unwrap()`/`expect()` outside tests
- Use `thiserror` for library errors, `anyhow` for binaries only
- Prefer `?` operator over match chains for error propagation

### Performance
- Always benchmark with `--release` flag
- Run `cargo clippy -- -D clippy::perf` for performance hints
- Avoid cloning in loops; use `.iter()` instead of `.into_iter()` for Copy types
- Prefer iterators over manual loops; avoid intermediate `.collect()` calls

### Linting
Run regularly: `cargo clippy --all-targets --all-features --locked -- -D warnings`

Key lints to watch:
- `redundant_clone` - unnecessary cloning
- `large_enum_variant` - oversized variants (consider boxing)
- `needless_collect` - premature collection

Use `#[expect(clippy::lint)]` over `#[allow(...)]` with justification comment.

### Testing
- Name tests descriptively: `process_should_return_error_when_input_empty()`
- (Tidepack: see the overrides above for what tests may exist and their shape; test names come from the layer file)

### Generics & Dispatch
- Prefer generics (static dispatch) for performance-critical code
- Use `dyn Trait` only when heterogeneous collections are needed
- Box at API boundaries, not internally

### Type State Pattern
Encode valid states in the type system to catch invalid operations at compile time:
```rust
struct Connection<State> { /* ... */ _state: PhantomData<State> }
struct Disconnected;
struct Connected;

impl Connection<Connected> {
    fn send(&self, data: &[u8]) { /* only connected can send */ }
}
```

### Documentation
- `//` comments explain *why* (safety, workarounds, design rationale)
- `///` doc comments explain *what* and *how* for public APIs
- (Tidepack: no `TODO` comments and no `deny(missing_docs)`, see the overrides above)
