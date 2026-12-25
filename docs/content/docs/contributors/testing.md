+++
title = "Testing"
description = "How to run tests in the GQLForge project."
+++

# Testing

GQLForge uses Rust's built-in test framework along with snapshot testing via the `insta` crate.

## Running All Tests

```bash
cargo test
```

This runs the full test suite including unit tests, integration tests, and snapshot tests.

## Running Specific Tests

Run tests for the main crate only:

```bash
cargo test -p gqlforge
```

Run a specific test by name:

```bash
cargo test test_name_here
```

## Execution Spec Tests

The primary integration test suite is `execution_spec`:

```bash
cargo test --test execution_spec
```

These tests define GraphQL configurations and expected outputs as specification files. Each spec describes a schema, an input query, and the expected response.

## Snapshot Testing with Insta

GQLForge uses [insta](https://insta.rs) for snapshot testing. When a test produces output that differs from the stored snapshot, the test fails.

### Reviewing Snapshot Changes

After making changes that intentionally alter output, review and accept the new snapshots:

```bash
cargo insta review
```

This opens an interactive prompt showing the diff between the old and new snapshot. Accept or reject each change.

### Updating All Snapshots

To accept all pending snapshot changes at once:

```bash
cargo insta accept
```

## PostgreSQL Integration Tests

To run PostgreSQL-specific integration tests:

```bash
cargo test --test postgres_execution_spec
```

These tests validate SQL DDL parsing and schema generation using the built-in SQL parser. They do **not** require a running PostgreSQL instance.

## Model-Based Tests

`specs/redis_listener.qnt` is a [Quint](https://quint.sh) model of the Redis Pub/Sub listener. A test in `src/cli/redis/listener/mbt.rs` generates traces from it and replays them against the implementation, so `cargo test` requires the Quint CLI:

```bash
npm install --global @informalsystems/quint
```

A failing run prints the seed that reproduces it. Set `QUINT_VERBOSE=1` to see each step:

```bash
QUINT_SEED=<seed> QUINT_VERBOSE=1 cargo test listener_follows_spec
```

After changing the spec, check its invariants over every reachable state (requires Java):

```bash
quint verify specs/redis_listener.qnt --invariant=safe --backend=tlc
```

## Kani Proofs

[Kani](https://model-checking.github.io/kani/) checks the functions in `#[cfg(kani)]` modules for panics and overflows over all inputs:

```bash
cargo install --locked kani-verifier
cargo kani --package gqlforge --lib
```

## Writing New Tests

When adding a new feature:

1. Write unit tests alongside your implementation code using `#[cfg(test)]` modules.
2. Add execution spec tests if the feature affects GraphQL query resolution.
3. Run `cargo test` to verify everything passes.
4. If snapshots change, review them with `cargo insta review` to confirm the changes are expected.
