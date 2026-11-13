// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! The one mapping from a gRPC status code to an HTTP status.
//!
//! ## Purpose
//! The node's HTTP surfaces (the actor gateway, the dashboard API, gRPC-Web rejections) all
//! turn a failed gRPC call into an HTTP response. They share this function, so the same failure
//! has the same HTTP status on every surface and a new surface cannot invent its own table.
//!
//! ## Architecture Context
//! Lives next to the authentication middleware because an authentication or authorization
//! refusal (`Unauthenticated`, `PermissionDenied`) is the failure every HTTP surface has to
//! report first and consistently.
//!
//! Decision: the table is the grpc-gateway one (the mapping the REST gateway generated from the
//! protos would use), so a client sees the same status whether it reaches a service through a
//! hand-written handler or through the gateway. Rejected alternative: a table per handler (the
//! tables would drift apart, for example on `FailedPrecondition`).
//!
//! | gRPC code            | HTTP status |
//! |----------------------|-------------|
//! | `Ok`                 | 200         |
//! | `InvalidArgument`    | 400         |
//! | `FailedPrecondition` | 400         |
//! | `OutOfRange`         | 400         |
//! | `Unauthenticated`    | 401         |
//! | `PermissionDenied`   | 403         |
//! | `NotFound`           | 404         |
//! | `AlreadyExists`      | 409         |
//! | `Aborted`            | 409         |
//! | `ResourceExhausted`  | 429         |
//! | `Cancelled`          | 499         |
//! | `Unknown`            | 500         |
//! | `Internal`           | 500         |
//! | `DataLoss`           | 500         |
//! | `Unimplemented`      | 501         |
//! | `Unavailable`        | 503         |
//! | `DeadlineExceeded`   | 504         |

use axum::http::StatusCode;
use tonic::Code;

/// The HTTP status of a failed gRPC call with `code`, per the table in the module docs.
///
/// The match is exhaustive over `tonic::Code`: a code added to tonic stops compiling here
/// instead of silently becoming a 500.
///
/// # Examples
/// ```
/// use axum::http::StatusCode;
/// use plexspaces_grpc_middleware::http_status::http_status_of_code;
///
/// assert_eq!(http_status_of_code(tonic::Code::PermissionDenied), StatusCode::FORBIDDEN);
/// ```
pub fn http_status_of_code(code: Code) -> StatusCode {
    match code {
        Code::Ok => StatusCode::OK,
        Code::InvalidArgument | Code::FailedPrecondition | Code::OutOfRange => {
            StatusCode::BAD_REQUEST
        }
        Code::Unauthenticated => StatusCode::UNAUTHORIZED,
        Code::PermissionDenied => StatusCode::FORBIDDEN,
        Code::NotFound => StatusCode::NOT_FOUND,
        Code::AlreadyExists | Code::Aborted => StatusCode::CONFLICT,
        Code::ResourceExhausted => StatusCode::TOO_MANY_REQUESTS,
        // nginx's "client closed request"; there is no registered status for it.
        Code::Cancelled => StatusCode::from_u16(499).expect("499 is a valid status code"),
        Code::Unknown | Code::Internal | Code::DataLoss => StatusCode::INTERNAL_SERVER_ERROR,
        Code::Unimplemented => StatusCode::NOT_IMPLEMENTED,
        Code::Unavailable => StatusCode::SERVICE_UNAVAILABLE,
        Code::DeadlineExceeded => StatusCode::GATEWAY_TIMEOUT,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// One assertion per code, so a change to any arm of the table names the code it broke.
    #[test]
    fn every_grpc_code_has_its_table_entry() {
        let table = [
            (Code::Ok, 200),
            (Code::Cancelled, 499),
            (Code::Unknown, 500),
            (Code::InvalidArgument, 400),
            (Code::DeadlineExceeded, 504),
            (Code::NotFound, 404),
            (Code::AlreadyExists, 409),
            (Code::PermissionDenied, 403),
            (Code::ResourceExhausted, 429),
            (Code::FailedPrecondition, 400),
            (Code::Aborted, 409),
            (Code::OutOfRange, 400),
            (Code::Unimplemented, 501),
            (Code::Internal, 500),
            (Code::Unavailable, 503),
            (Code::DataLoss, 500),
            (Code::Unauthenticated, 401),
        ];
        for (code, expected) in table {
            assert_eq!(http_status_of_code(code).as_u16(), expected, "{code:?}");
        }
    }
}
