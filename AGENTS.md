# Working in perpcity-rust-sdk

This crate is the truth about the chain for Perp City markets, and it is
a product: outside market makers will build on it. It is also
design-anchored: the design lives in the repo, beside the code, as a
graph of nodes, and it is part of what a change must keep true.

## Before you change anything

1. Read [`DESIGN.md`](DESIGN.md), the root node: the forces, the mental
   model, the type map, and the edges between components.
2. Read the `DESIGN.md` of the component you are changing (every
   top-level module has one beside its code). Follow its edges to the
   nodes it consumes from and provides to before you touch a type.
3. Check the node's terminology section for the word, and the root's for
   the cross-cutting ones. A new concept gets a new word with one home;
   an existing concept is called what it is already called.

## Rules that are not negotiable

- **Strategy belongs above.** No policy about when or how much to trade
  lives here. A `sol!` block, a storage slot, a port of contract math or a
  send pipeline belongs here; a decision does not.
- **Bindings match deployed bytecode**, verified live and locked in
  `abi_lock`. Every event the served build emits decodes. See
  `contracts/DESIGN.md`.
- **Money is exact.** Ported math is transcribed one-to-one in integers
  with the contract's rounding and anchored to a golden vector from real
  chain state. The f64 surface is for humans and is named so.
- **A read's tense is the receiver's.** `MarketReader` reads now;
  `StateAt` reads at a block. No read takes a block argument.
- **A value with an invariant is a validated value**: one constructor,
  one check, at the boundary the value entered. Loose fields that together
  mean something are a type waiting to exist.
- **Every failure is a typed variant with a stated transience.**
- **One implementation per concept.** Before adding a helper, search for
  the existing one and export it.

## When you change a component

- Update its `DESIGN.md` in the same change: the type table, the edges,
  the terminology, the accepted structure, the debts. A shape the design
  graph questions and the design keeps goes in "Accepted structure" with
  the argument for it; work owed goes in "Debts". If the node became
  harder to write, say so
  in the PR; that is the design degrading and it is worth a conversation
  before it lands.
- A new or changed type gets a row in the node's type table, and its
  *Produced by* and *Consumed by* cells link the functions that make it
  and take it, with the reason it is shaped for them. Every such link is
  checked against the real signature: write the name, run
  `cargo xtask design --fmt` to canonicalise the link targets, and
  `cargo xtask design --check` to verify the claims and the invariants
  listed in the root node. `cargo xtask design --open` draws the graph,
  and `--diff origin/main` says what your change did to it, which the
  design job also posts on the pull request: a new island, dead end,
  two-cycle or unnamed flow there is a question the PR answers by removing
  it, by naming it in a type table, or by naming it in the accepted
  structure or debts of the node that owns the type.
- A behaviour that a caller can observe gets a changelog entry under
  `[Unreleased]`, breaking changes first. A change that breaks the public
  API also bumps the version in `Cargo.toml` in the same PR (a minor bump
  before 1.0); CI compares the API against the last release tag with
  `cargo-semver-checks` and fails a break the version does not announce.
- Imports at the top of the file, grouped std / external / crate, never
  an inline path. Terse docs: one fact, one home, no history.
- Commit messages are one to three sentences of prose. No trailers.

## The gate

Every commit passes all four, in this order:

```bash
cargo fmt --all --check
cargo clippy --all-targets            # zero warnings
cargo test
RUSTDOCFLAGS="-D warnings" cargo doc --no-deps --all-features
cargo xtask design --check            # needs the nightly named in xtask/src/rustdoc.rs
cargo test -p xtask                   # when xtask changed: every invariant fires on its plant
```

The design check resolves every name in every `DESIGN.md` against
rustdoc's JSON, so a type renamed without its node updated fails here,
as does a producer or consumer a table names that the signature does
not back, and any invariant in the root node's list.
