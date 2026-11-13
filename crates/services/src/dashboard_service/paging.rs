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

//! Offset/limit pagination shared by every dashboard listing.

use plexspaces_common::{DEFAULT_PAGE_SIZE, MAX_PAGE_SIZE};
use plexspaces_proto::common::v1::{PageRequest, PageResponse};

use super::service::DashboardServiceImpl;

impl DashboardServiceImpl {
    /// Apply pagination to a vector using offset and limit
    pub(super) fn apply_pagination<T: Clone>(
        items: Vec<T>,
        page_request: Option<PageRequest>,
    ) -> (Vec<T>, PageResponse) {
        let (offset, limit) = Self::page_window(page_request.as_ref());

        let total_size = items.len();
        let start = offset.min(total_size);
        let end = (start + limit).min(total_size);

        let paginated_items = items[start..end].to_vec();
        let has_next = end < total_size;

        let page_response = PageResponse {
            request_id: ulid::Ulid::new().to_string(),
            total_size: total_size as i32,
            total_size_known: true,
            offset: start as i32,
            limit: limit as i32,
            has_next,
        };

        (paginated_items, page_response)
    }

    pub(super) fn page_window(page_request: Option<&PageRequest>) -> (usize, usize) {
        let offset = page_request.map(|p| p.offset.max(0) as usize).unwrap_or(0);
        let limit = match page_request.map(|p| p.limit) {
            Some(limit) if limit > 0 => (limit as usize).min(MAX_PAGE_SIZE),
            _ => DEFAULT_PAGE_SIZE,
        };
        (offset, limit)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn page(offset: i32, limit: i32) -> PageRequest {
        PageRequest { offset, limit, ..Default::default() }
    }

    #[test]
    fn an_unset_limit_is_the_common_default_and_a_large_one_is_capped() {
        let window = DashboardServiceImpl::page_window;
        assert_eq!(window(None), (0, DEFAULT_PAGE_SIZE));
        assert_eq!(window(Some(&page(-3, 0))), (0, DEFAULT_PAGE_SIZE));
        assert_eq!(window(Some(&page(5, 7))), (5, 7));
        assert_eq!(window(Some(&page(0, MAX_PAGE_SIZE as i32 + 1))), (0, MAX_PAGE_SIZE));
    }
}
