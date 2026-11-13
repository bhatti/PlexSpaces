// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! Single integration-test binary for `plexspaces-channel`.
//!
//! Tests exercise only the crate's public API. None sleep: asynchronous delivery is awaited
//! (`dequeue`), timeouts run on paused tokio time, and "has not happened yet" is asserted by
//! polling a future once with `tokio_test`. The binary needs the `mailbox` feature (its only
//! suite today); `Cargo.toml` declares that via `required-features`.

mod suite;
