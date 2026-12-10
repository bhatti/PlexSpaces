// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Re-export of the elastic pool contract, which lives in `plexspaces-common` (the
//! STATELESS_WORKER facet needs it); keeps the `elastic_pool::` path node crates use.

pub use plexspaces_common::elastic_pool::{ElasticPoolService, PoolServiceError};
