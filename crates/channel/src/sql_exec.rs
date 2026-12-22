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

//! Statement execution helpers for the SQL channel.
//!
//! The SQL channel writes each statement once for SQLite and PostgreSQL (see
//! [`plexspaces_db::SqlPool`]). Statements bind a plain slice of [`Arg`]s, so no call site needs
//! to know which database it runs on, and the helpers here map `sqlx` errors to
//! [`ChannelError`].

use crate::{ChannelError, ChannelResult};
use plexspaces_db::{on_pool, SqlPool};
use sqlx::Row;

/// A statement argument. One enum so a statement's bindings are a plain slice.
#[derive(Clone, Copy)]
pub(crate) enum Arg<'a> {
    Str(&'a str),
    Int(i64),
    Bool(bool),
    Bytes(&'a [u8]),
}

/// Applies `$args` to the query `$query` in order.
macro_rules! bind_all {
    ($query:expr, $args:expr) => {{
        let mut query = $query;
        for arg in $args {
            query = match *arg {
                Arg::Str(v) => query.bind(v),
                Arg::Int(v) => query.bind(v),
                Arg::Bool(v) => query.bind(v),
                Arg::Bytes(v) => query.bind(v),
            };
        }
        query
    }};
}

/// The `channel_messages` columns a claim returns, with timestamps in epoch milliseconds.
pub(crate) struct MessageRow {
    pub id: String,
    pub message: Vec<u8>,
    pub delivery_count: i32,
    pub created_ms: i64,
}

fn backend_error(what: &str, e: sqlx::Error) -> ChannelError {
    ChannelError::BackendError(format!("{what}: {e}"))
}

/// Executes `sql` and returns the number of affected rows. Every `sql` here is built by this crate
/// from fixed templates (values travel as binds), which is what `AssertSqlSafe` asserts.
pub(crate) async fn execute(
    pool: &SqlPool,
    what: &str,
    sql: &str,
    args: &[Arg<'_>],
) -> ChannelResult<u64> {
    on_pool!(pool, p => bind_all!(sqlx::query(sqlx::AssertSqlSafe(sql)), args)
        .execute(p)
        .await
        .map(|r| r.rows_affected()))
    .map_err(|e| backend_error(what, e))
}

/// Returns the first column of the first row as an integer, or `None` without a row.
pub(crate) async fn scalar(
    pool: &SqlPool,
    what: &str,
    sql: &str,
    args: &[Arg<'_>],
) -> ChannelResult<Option<i64>> {
    on_pool!(pool, p => bind_all!(sqlx::query_scalar::<_, i64>(sqlx::AssertSqlSafe(sql)), args)
        .fetch_optional(p)
        .await)
    .map_err(|e| backend_error(what, e))
}

/// Returns `(integer, text)` of the first row's first two columns, or `None` without a row.
pub(crate) async fn pair(
    pool: &SqlPool,
    what: &str,
    sql: &str,
    args: &[Arg<'_>],
) -> ChannelResult<Option<(i64, String)>> {
    on_pool!(pool, p => bind_all!(sqlx::query_as::<_, (i64, String)>(sqlx::AssertSqlSafe(sql)), args)
        .fetch_optional(p)
        .await)
    .map_err(|e| backend_error(what, e))
}

/// Returns the first three text columns of every row.
pub(crate) async fn text_triples(
    pool: &SqlPool,
    what: &str,
    sql: &str,
    args: &[Arg<'_>],
) -> ChannelResult<Vec<(String, String, String)>> {
    on_pool!(pool, p => bind_all!(sqlx::query_as::<_, (String, String, String)>(sqlx::AssertSqlSafe(sql)), args)
        .fetch_all(p)
        .await)
    .map_err(|e| backend_error(what, e))
}

/// Fetches rows whose columns are exactly the [`MessageRow`] fields, in field order.
pub(crate) async fn message_rows(
    pool: &SqlPool,
    what: &str,
    sql: &str,
    args: &[Arg<'_>],
) -> ChannelResult<Vec<MessageRow>> {
    on_pool!(pool, p => {
        let rows = bind_all!(sqlx::query(sqlx::AssertSqlSafe(sql)), args).fetch_all(p).await;
        rows.map(|rows| rows.iter().map(|row| MessageRow {
            id: row.get(0),
            message: row.get(1),
            delivery_count: row.get(2),
            created_ms: row.get(3),
        }).collect())
    })
    .map_err(|e| backend_error(what, e))
}
