# WASM Test Fixtures

This directory contains pre-built WASM files used by integration tests.

## Purpose

These files are checked into git to avoid:
- Build dependencies during test execution
- Long waits for WASM compilation
- Test failures due to missing build artifacts

## Files

- `calculator_actor.wasm` - Pre-built calculator actor WASM component (about 13 MB). Tests in the
  wasm-runtime, node and dashboard crates load it through
  `plexspaces_test_utils::fixtures::calculator_wasm_bytes()`; a missing file fails those tests.
- `dispatch_test/dispatch_test_actor.wasm` - Minimal two-class Python actor used by the dispatch
  tests in the node and application crates. Tests load it through
  `plexspaces_test_utils::fixtures::dispatch_test_wasm_bytes()`; a missing file fails those tests.
  Rebuild with `dispatch_test/build.sh`.

## Updating Fixtures

If the WASM files need to be updated:

1. Build the component from the Rust calculator example (needs `wasm-tools` and the
   `wasm32-wasip1` target):
   ```bash
   cd examples/rust/apps/calculator
   ./build.sh
   ```

2. Move the built file into the fixtures directory:
   ```bash
   mv examples/rust/apps/calculator/calculator_actor.wasm \
      crates/wasm-runtime/tests/fixtures/calculator_actor.wasm
   ```

3. Commit the updated fixture to git

## Note

These files should be checked into git (not in .gitignore) so tests can run without build dependencies.















