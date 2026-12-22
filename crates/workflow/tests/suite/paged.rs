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

//! Full reads of the paged `WorkflowStorage` lists, for tests that want every row.
//!
//! ## Purpose
//! Every storage list is a keyset page now. Most tests only want "all rows"; these helpers read
//! page after page until the storage says there is no next page. They use a deliberately SMALL
//! page ([`TEST_PAGE`]), so that every test that reads a list this way also crosses page
//! boundaries on the little data it has.
//!
//! ## Design decisions
//! - **The end is the absent cursor, never a short page** (the contract on the trait), so a
//!   backend that returns a short page with a cursor is read to the end.
//! - **A page budget** ([`MAX_TEST_PAGES`]) turns a cursor that never ends (a repeat) into a
//!   failed test instead of a hang.

use plexspaces_actor::RequestContext;
use plexspaces_common::paging::Page;
use plexspaces_workflow::{
    CursorPageRequest, ExecutionStatus, RecoveryScope, StepExecution, WorkflowDefinition,
    WorkflowError, WorkflowExecution, WorkflowStorage,
};
use std::future::Future;

/// Rows per page of the full reads: small, so that tests cross page boundaries.
pub const TEST_PAGE: usize = 3;

/// Pages a full read may take before it is declared stuck.
const MAX_TEST_PAGES: usize = 100_000;

/// Reads a list page after page until there is no next token.
///
/// # Panics
/// If the list does not end within [`MAX_TEST_PAGES`] pages, or a token repeats.
pub async fn collect<T, F, Fut>(limit: usize, fetch: F) -> Result<Vec<T>, WorkflowError>
where
    F: FnMut(CursorPageRequest) -> Fut,
    Fut: Future<Output = Result<Page<T>, WorkflowError>>,
{
    collect_after(CursorPageRequest::first(limit), fetch).await
}

/// Like [`collect`], starting at `first` (a page request that may carry a token), for tests that
/// read one page, change the data, and read on.
pub async fn collect_after<T, F, Fut>(
    first: CursorPageRequest,
    mut fetch: F,
) -> Result<Vec<T>, WorkflowError>
where
    F: FnMut(CursorPageRequest) -> Fut,
    Fut: Future<Output = Result<Page<T>, WorkflowError>>,
{
    let limit = first.limit;
    let mut all = Vec::new();
    let mut request = first;
    let mut last_token: Option<String> = None;
    for _ in 0..MAX_TEST_PAGES {
        let page = fetch(request).await?;
        all.extend(page.items);
        if page.next.is_some() {
            assert_ne!(
                page.next, last_token,
                "a page token repeated: the sweep is stuck"
            );
        }
        last_token = page.next.clone();
        match CursorPageRequest::following(limit, page.next) {
            Some(next) => request = next,
            None => return Ok(all),
        }
    }
    panic!("the list did not end within {MAX_TEST_PAGES} pages");
}

/// Reads a list page after page and keeps the pages themselves, to assert on their boundaries.
///
/// # Panics
/// On a failed page, or if the list does not end within [`MAX_TEST_PAGES`] pages.
pub async fn pages<T, F, Fut>(limit: usize, mut fetch: F) -> Vec<Page<T>>
where
    F: FnMut(CursorPageRequest) -> Fut,
    Fut: Future<Output = Result<Page<T>, WorkflowError>>,
{
    let mut all = Vec::new();
    let mut request = CursorPageRequest::first(limit);
    for _ in 0..MAX_TEST_PAGES {
        let page = fetch(request).await.expect("a page of the list");
        let next = page.next.clone();
        all.push(page);
        match CursorPageRequest::following(limit, next) {
            Some(next) => request = next,
            None => return all,
        }
    }
    panic!("the list did not end within {MAX_TEST_PAGES} pages");
}

/// Every step execution of `execution_id`, oldest first.
pub async fn full_history(
    storage: &dyn WorkflowStorage,
    ctx: &RequestContext,
    execution_id: &str,
) -> Result<Vec<StepExecution>, WorkflowError> {
    collect(TEST_PAGE, |page| {
        storage.get_step_execution_history(ctx, execution_id, page)
    })
    .await
}

/// Every definition of the scope (optionally of a name prefix), by id then version.
pub async fn all_definitions(
    storage: &dyn WorkflowStorage,
    ctx: &RequestContext,
    name_prefix: Option<&str>,
) -> Result<Vec<WorkflowDefinition>, WorkflowError> {
    collect(TEST_PAGE, |page| {
        storage.list_definitions(ctx, name_prefix, page)
    })
    .await
}

/// Every version of definition `id`.
pub async fn all_versions(
    storage: &dyn WorkflowStorage,
    ctx: &RequestContext,
    id: &str,
) -> Result<Vec<String>, WorkflowError> {
    collect(TEST_PAGE, |page| {
        storage.list_definition_versions(ctx, id, page)
    })
    .await
}

/// Every execution of the scope in `statuses` (optionally of one node).
pub async fn all_executions(
    storage: &dyn WorkflowStorage,
    ctx: &RequestContext,
    statuses: Vec<ExecutionStatus>,
    node_id: Option<&str>,
) -> Result<Vec<WorkflowExecution>, WorkflowError> {
    collect(TEST_PAGE, |page| {
        storage.list_executions_by_status(ctx, statuses.clone(), node_id, None, page)
    })
    .await
}

/// Every stale execution (of one scope when `only_scope` is given).
pub async fn all_stale(
    storage: &dyn WorkflowStorage,
    recovery: &RecoveryScope,
    only_scope: Option<(&str, &str)>,
    threshold: u64,
    statuses: Vec<ExecutionStatus>,
) -> Result<Vec<(RequestContext, WorkflowExecution)>, WorkflowError> {
    collect(TEST_PAGE, |page| {
        storage.list_stale_executions(recovery, only_scope, threshold, statuses.clone(), page)
    })
    .await
}
