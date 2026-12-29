# intentumdiff-groovy-parser

[![CI](https://github.com/buchochelliq-labs/intentumdiff-groovy-parser/actions/workflows/ci.yml/badge.svg)](https://github.com/buchochelliq-labs/intentumdiff-groovy-parser/actions/workflows/ci.yml)
[![License: MIT](https://img.shields.io/badge/License-MIT-yellow.svg)](LICENSE)
[![Rust 1.95](https://img.shields.io/badge/rust-1.95-orange.svg)](https://www.rust-lang.org/)

The **groovy parser plugin** for IntentumDiff — a Wasm component (WASI p2, Component Model)
implementing the `intentdiff:plugin` parser interface: it emits a deterministic
`SemanticNode` tree for groovy sources.

## Build

```bash
cargo build --release --target wasm32-wasip2
```

Toolchain: Rust 1.93.0 (pinned in CI). Tests: `cargo test`.

CI is a thin caller of the reusable `parser-ci.yml` owned by
[intentumdiff-plugin-sdk](https://github.com/buchochelliq-labs/intentumdiff-plugin-sdk) —
parser-CI fixes happen once there, not per parser repo. The `.claude/skills/` copies are
stamped from the SDK master; edits belong there.

## Grammar

[dekobon/tree-sitter-groovy](https://github.com/dekobon/tree-sitter-groovy) 0.9.0, vendored in
`patches/dekobon-tree-sitter-groovy` with a note on how to build its WebAssembly archive again. A
file with syntax that the grammar cannot read gives a tree in which every
unread place is an `ERROR` node, so the engine knows that it has not seen all of the file.

## Provenance

Migrated files-only (no history) from the IntentumDiff monorepo
(`buchochelliq-labs/intentumdiff`), which remains the archive of record.

License: MIT.
