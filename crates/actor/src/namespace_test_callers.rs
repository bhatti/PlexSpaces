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

//! The callers and namespace cases the services' authorization tests share, so every service is
//! exercised with the same table. Test support only (the `test-support` feature).

use tonic::metadata::MetadataValue;
use tonic::{Code, Request, Status};

/// The one message a refused namespace carries, whatever the resource: the text of
/// `RequestContextError::NamespaceNotAllowed`, so tests do not repeat the literal.
pub fn denied_message() -> String {
    crate::RequestContextError::NamespaceNotAllowed.to_string()
}
/// The tenant of every caller.
pub const TENANT: &str = "t1";
/// The namespace restricted callers hold.
pub const OWN: &str = "ns-a";
/// A namespace restricted callers do not hold.
pub const OTHER: &str = "ns-b";

/// What a request names: its own namespace, another one, or none at all.
#[derive(Clone, Copy, Debug)]
pub enum Case {
    /// The caller's header and the named namespace are `OWN`.
    Own,
    /// The header is `OWN`, the named namespace `OTHER`.
    Other,
    /// Neither the header nor the named namespace is given.
    Empty,
}

impl Case {
    /// Every case.
    pub const ALL: [Case; 3] = [Case::Own, Case::Other, Case::Empty];

    /// The `x-namespace` header the layer stamps.
    pub fn header(self) -> &'static str {
        match self {
            Case::Own | Case::Other => OWN,
            Case::Empty => "",
        }
    }

    /// The namespace a body field names ("" = none).
    pub fn body(self) -> &'static str {
        match self {
            Case::Own => OWN,
            Case::Other => OTHER,
            Case::Empty => "",
        }
    }

    /// The namespace an embedded actor id names (an id always names one).
    pub fn embedded(self) -> &'static str {
        match self {
            Case::Own | Case::Empty => OWN,
            Case::Other => OTHER,
        }
    }

    fn index(self) -> usize {
        self as usize
    }
}

/// A caller as the auth layer presents it to a service, with the cases it may reach.
pub struct Caller {
    /// For failure messages.
    pub name: &'static str,
    admin: bool,
    user: bool,
    grant: Option<&'static str>,
    /// Whether the service refuses `[Own, Other, Empty]`.
    denied: [bool; 3],
}

impl Caller {
    /// Whether this caller is refused in `case`.
    pub fn is_denied(&self, case: Case) -> bool {
        self.denied[case.index()]
    }

    /// The namespaces of `existing` a tenant-wide list shows this caller: all of them for a
    /// wildcard or admin, the one it holds for a restricted token, none without a grant.
    pub fn visible<'a>(&self, existing: &[&'a str]) -> Vec<&'a str> {
        match self.grant {
            _ if self.admin => existing.to_vec(),
            Some("*") => existing.to_vec(),
            Some(held) => existing
                .iter()
                .copied()
                .filter(|namespace| *namespace == held)
                .collect(),
            None => Vec::new(),
        }
    }
}

/// Restricted token, wildcard token, tenant admin, token without a grant, delegated node
/// call (carries `*`, no user). The system scope has no wire form; tests build it in process.
pub static CALLERS: [Caller; 5] = [
    Caller {
        name: "restricted",
        admin: false,
        user: true,
        grant: Some(OWN),
        denied: [false, true, true],
    },
    Caller {
        name: "wildcard",
        admin: false,
        user: true,
        grant: Some("*"),
        denied: [false; 3],
    },
    Caller {
        name: "tenant admin",
        admin: true,
        user: true,
        grant: Some("*"),
        denied: [false; 3],
    },
    Caller {
        name: "no claim",
        admin: false,
        user: true,
        grant: None,
        denied: [true; 3],
    },
    Caller {
        name: "delegated",
        admin: false,
        user: false,
        grant: Some("*"),
        denied: [false; 3],
    },
];

/// `message` as `caller` sends it in `case`: the identity headers and the marker the layer stamps.
pub fn request<T>(caller: &Caller, case: Case, message: T) -> Request<T> {
    request_in(caller, case.header(), message)
}

/// `message` as `caller` sends it with the `x-namespace` header `namespace` ("" = none), for a
/// service that reads only the header (the body names no namespace).
pub fn request_in<T>(caller: &Caller, namespace: &str, message: T) -> Request<T> {
    let mut request = Request::new(message);
    // The auth layer marks every request it processes; a service that authenticates reads it.
    request
        .extensions_mut()
        .insert(crate::AuthLayerApplied::new(true));
    let metadata = request.metadata_mut();
    let mut put = |name: &'static str, value: &str| {
        metadata.insert(name, MetadataValue::try_from(value).expect("ascii header"));
    };
    put("x-tenant-id", TENANT);
    if !namespace.is_empty() {
        put("x-namespace", namespace);
    }
    if caller.user {
        put("x-user-id", "u1");
    }
    if caller.admin {
        put("x-admin", "true");
    }
    if let Some(grant) = caller.grant {
        put("x-allowed-namespaces", grant);
    }
    request
}

/// Asserts a refused call carries exactly the fixed denial, and a call that was not refused
/// ended with one of `reached` (`Code::Ok` for success) and not with the denial message.
pub fn assert_outcome<T: std::fmt::Debug>(
    label: &str,
    result: Result<T, Status>,
    denied: bool,
    reached: &[Code],
) {
    let denial = denied_message();
    match (result, denied) {
        (Err(status), true) => {
            assert_eq!(status.code(), Code::PermissionDenied, "{label}: {status}");
            assert_eq!(status.message(), denial, "{label}");
        }
        (Ok(value), true) => panic!("{label}: expected a denial, got {value:?}"),
        (Err(status), false) => {
            assert!(
                reached.contains(&status.code()),
                "{label}: unexpected {status}"
            );
            assert_ne!(status.message(), denial, "{label}: refused");
        }
        (Ok(_), false) => assert!(reached.contains(&Code::Ok), "{label}: unexpected success"),
    }
}
