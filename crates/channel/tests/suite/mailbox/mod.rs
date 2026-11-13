// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

mod backpressure;
mod common;
mod control_lane;
mod dequeue;
mod footprint;
mod idempotency;
mod metrics;
mod ordering;
mod overwrite;
mod shutdown;
#[cfg(feature = "mailbox-sqlite")]
mod durable;
