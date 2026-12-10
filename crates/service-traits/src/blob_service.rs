// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Re-export of the blob service contract, which lives in `plexspaces-common` because the
//! facet crate, which this crate depends on, needs it. One re-export point for node crates.

pub use plexspaces_common::blob::{
    BlobServiceError, BlobServiceTrait, ListFilters, UploadBlobParams,
};
