// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Checked-in binary test fixtures shared across crates.
//!
//! The fixtures live in `crates/wasm-runtime/tests/fixtures` (see its README). They are part of
//! the repository, so a missing fixture is a broken checkout and fails the test instead of
//! skipping it.

use std::path::PathBuf;
use std::sync::OnceLock;

/// Path of the pre-built calculator actor component (about 13 MB).
pub fn calculator_wasm_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../wasm-runtime/tests/fixtures/calculator_actor.wasm")
}

/// Reads a checked-in fixture; a missing one is a broken checkout, so it fails the test.
fn read_fixture(path: PathBuf) -> Vec<u8> {
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "checked-in fixture {} is missing or unreadable: {e}",
            path.display()
        )
    })
}

/// Bytes of the calculator actor component, read once per test process and shared.
///
/// # Panics
/// When the checked-in fixture is missing or unreadable.
pub fn calculator_wasm_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| read_fixture(calculator_wasm_path()))
}

/// Path of the pre-built two-class dispatch actor component (`PingActor`, `EchoActor`).
pub fn dispatch_test_wasm_path() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("../wasm-runtime/tests/fixtures/dispatch_test/dispatch_test_actor.wasm")
}

/// Bytes of the dispatch actor component, read once per test process and shared.
///
/// # Panics
/// When the checked-in fixture is missing or unreadable.
pub fn dispatch_test_wasm_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| read_fixture(dispatch_test_wasm_path()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculator_fixture_is_a_wasm_binary() {
        let bytes = calculator_wasm_bytes();
        assert_eq!(&bytes[..4], b"\0asm");
        assert!(
            std::ptr::eq(bytes, calculator_wasm_bytes()),
            "bytes are cached"
        );
    }

    #[test]
    fn dispatch_test_fixture_is_a_wasm_binary() {
        let bytes = dispatch_test_wasm_bytes();
        assert_eq!(&bytes[..4], b"\0asm");
        assert!(
            std::ptr::eq(bytes, dispatch_test_wasm_bytes()),
            "bytes are cached"
        );
    }
}
