// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.
//
// PlexSpaces is free software: you can redistribute it and/or modify
// it under the terms of the GNU Affero General Public License as published by
// the Free Software Foundation, either version 3 of the License, or
// (at your option) any later version.
//
// PlexSpaces is distributed in the hope that it will be useful,
// but WITHOUT ANY WARRANTY; without even the implied warranty of
// MERCHANTABILITY or FITNESS FOR A PARTICULAR PURPOSE. See the
// GNU Affero General Public License for more details.
//
// You should have received a copy of the GNU Affero General Public License
// along with PlexSpaces. If not, see <https://www.gnu.org/licenses/>.

//! S3 client construction shared by bucket setup and presigned URLs.

use crate::{BlobConfig, BlobConfigExt, BlobError, BlobResult};
use aws_sdk_s3::config::{Credentials, Region};
use aws_sdk_s3::Client;

/// Region used when the configuration names none; S3-compatible stores ignore it.
pub(crate) const DEFAULT_REGION: &str = "us-east-1";

/// Region of `config`, falling back to [`DEFAULT_REGION`].
pub(crate) fn region_of(config: &BlobConfig) -> &str {
    if config.region.is_empty() {
        DEFAULT_REGION
    } else {
        &config.region
    }
}

/// Build a path-style S3 client for `config`'s credentials, region and (custom) endpoint.
pub(crate) fn build_client(config: &BlobConfig) -> BlobResult<Client> {
    let access_key = config
        .get_access_key_id()
        .ok_or_else(|| BlobError::ConfigError("access_key_id is required".to_string()))?;
    let secret_key = config
        .get_secret_access_key()
        .ok_or_else(|| BlobError::ConfigError("secret_access_key is required".to_string()))?;

    let mut builder = aws_sdk_s3::Config::builder()
        .credentials_provider(Credentials::new(
            access_key,
            secret_key,
            None,
            None,
            "plexspaces-blob",
        ))
        .region(Region::new(region_of(config).to_string()))
        .behavior_version_latest();
    if !config.endpoint.is_empty() {
        builder = builder
            .endpoint_url(&config.endpoint)
            .force_path_style(true);
    }
    Ok(Client::from_conf(builder.build()))
}
