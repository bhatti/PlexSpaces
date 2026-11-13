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

/// Bytes of the calculator actor component, read once per test process and shared.
///
/// The read is synchronous and holds no lock across an `.await`: concurrent first callers
/// block briefly on the one-time initialisation, later callers get the cached slice.
///
/// # Panics
/// When the checked-in fixture is missing or unreadable.
pub fn calculator_wasm_bytes() -> &'static [u8] {
    static BYTES: OnceLock<Vec<u8>> = OnceLock::new();
    BYTES.get_or_init(|| {
        let path = calculator_wasm_path();
        std::fs::read(&path).unwrap_or_else(|e| {
            panic!(
                "checked-in fixture {} is missing or unreadable: {e}",
                path.display()
            )
        })
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calculator_fixture_is_a_wasm_binary() {
        let bytes = calculator_wasm_bytes();
        assert_eq!(&bytes[..4], b"\0asm");
        assert!(std::ptr::eq(bytes, calculator_wasm_bytes()), "bytes are cached");
    }
}
