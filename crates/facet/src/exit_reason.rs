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

//! Exit reasons (Erlang/OTP style)
//!
//! ## Purpose
//! Defines why an actor terminated, so supervisors, links, monitors and facet lifecycle hooks
//! can decide what to do. This is the single Rust exit-reason type: the facet crate sits below
//! the actor crate, so the linked actor is identified by its canonical string form rather than
//! an `ActorId`.
//!
//! ## Proto relation
//! The wire enum `plexspaces.actor.v1.ExitReason` (plus `ExitReasonDetails` for the payloads of
//! `Error` and `Linked`) is the contract; this type is its payload-carrying runtime view and
//! converts losslessly in both directions.

use plexspaces_proto::v1::actor::{
    ExitReason as ProtoExitReason, ExitReasonDetails as ProtoExitReasonDetails,
};

/// Exit reason for actor termination (Erlang/OTP-style)
///
/// - `Normal`: normal termination (not an error)
/// - `Shutdown`: graceful shutdown requested
/// - `Killed`: forcefully killed
/// - `Error`: terminated with an error message
/// - `Linked`: a linked actor died
///
/// Used by `Actor::terminate()`/`handle_exit()`, propagated to linked actors (cascading crash
/// unless the peer traps exits) and used by supervisors to decide restarts.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ExitReason {
    /// Normal termination (not an error)
    Normal,
    /// Shutdown requested (graceful)
    Shutdown,
    /// Killed forcefully
    Killed,
    /// Error with message
    Error(String),
    /// Linked actor died
    Linked {
        /// Canonical ID of the linked actor that died
        actor_id: String,
        /// The exit reason from the linked actor
        reason: Box<ExitReason>,
    },
}

impl ExitReason {
    /// Convert to the proto `ExitReason` enum (payloads travel in [`Self::to_proto_details`]).
    pub fn to_proto(&self) -> ProtoExitReason {
        match self {
            ExitReason::Normal => ProtoExitReason::ExitReasonNormal,
            ExitReason::Shutdown => ProtoExitReason::ExitReasonShutdown,
            ExitReason::Killed => ProtoExitReason::ExitReasonKilled,
            ExitReason::Error(_) => ProtoExitReason::ExitReasonError,
            ExitReason::Linked { .. } => ProtoExitReason::ExitReasonLinked,
        }
    }

    /// Convert to proto `ExitReasonDetails` for the reasons that carry a payload.
    pub fn to_proto_details(&self) -> Option<ProtoExitReasonDetails> {
        match self {
            ExitReason::Error(msg) => Some(ProtoExitReasonDetails {
                error_message: msg.clone(),
                linked_actor_id: String::new(),
                linked_reason: ProtoExitReason::ExitReasonUnspecified as i32,
            }),
            ExitReason::Linked { actor_id, reason } => Some(ProtoExitReasonDetails {
                error_message: String::new(),
                linked_actor_id: actor_id.clone(),
                linked_reason: reason.to_proto() as i32,
            }),
            _ => None,
        }
    }

    /// Convert from the proto enum and its optional details.
    ///
    /// `Unspecified` maps to `Normal`; a missing error message becomes `"unknown error"`, a
    /// missing linked actor id stays empty and a missing nested reason is `Normal`.
    pub fn from_proto(proto: ProtoExitReason, details: Option<&ProtoExitReasonDetails>) -> Self {
        match proto {
            ProtoExitReason::ExitReasonNormal | ProtoExitReason::ExitReasonUnspecified => {
                ExitReason::Normal
            }
            ProtoExitReason::ExitReasonShutdown => ExitReason::Shutdown,
            ProtoExitReason::ExitReasonKilled => ExitReason::Killed,
            ProtoExitReason::ExitReasonError => ExitReason::Error(
                details
                    .map(|d| d.error_message.as_str())
                    .filter(|m| !m.is_empty())
                    .unwrap_or("unknown error")
                    .to_string(),
            ),
            ProtoExitReason::ExitReasonLinked => ExitReason::Linked {
                actor_id: details.map(|d| d.linked_actor_id.clone()).unwrap_or_default(),
                reason: Box::new(
                    details
                        .and_then(|d| ProtoExitReason::try_from(d.linked_reason).ok())
                        .filter(|r| *r != ProtoExitReason::ExitReasonUnspecified)
                        .map_or(ExitReason::Normal, |r| ExitReason::from_proto(r, None)),
                ),
            },
        }
    }

    /// Check if this is a normal exit (not an error)
    pub fn is_normal(&self) -> bool {
        matches!(self, ExitReason::Normal)
    }

    /// Check if this is an error exit
    pub fn is_error(&self) -> bool {
        matches!(self, ExitReason::Error(_) | ExitReason::Linked { .. })
    }

    /// Get the error message if this is an error exit (looking through `Linked`)
    pub fn error_message(&self) -> Option<&str> {
        match self {
            ExitReason::Error(msg) => Some(msg.as_str()),
            ExitReason::Linked { reason, .. } => reason.error_message(),
            _ => None,
        }
    }
}

/// Parses the `<actor_id>:<reason>` tail of a `linked:` string.
///
/// A canonical actor id is `name//type::namespace@node` and itself contains `:`, so the id ends
/// at the first `:` after the first `@` (node ids therefore must not contain `:`). Returns
/// `None` when there is no `@` or no reason after the id.
fn parse_linked(rest: &str) -> Option<ExitReason> {
    let at = rest.find('@')?;
    let colon = at + rest[at..].find(':')?;
    let (id, reason) = (&rest[..colon], &rest[colon + 1..]);
    Some(ExitReason::Linked {
        actor_id: id.to_string(),
        reason: Box::new(reason.parse().unwrap_or(ExitReason::Normal)),
    })
}

impl std::str::FromStr for ExitReason {
    type Err = std::convert::Infallible;

    /// Parse the wire format written by `plexspaces_actor::exit_reason_to_string`; this is the
    /// only exit-reason string parser.
    ///
    /// - `"normal"` -> `Normal`
    /// - `"shutdown"` -> `Shutdown`
    /// - `"killed"` -> `Killed`
    /// - `"linked:<actor_id>:<reason>"` -> `Linked { .. }` (the nested reason uses this same format)
    /// - anything else -> `Error(s.to_string())`
    ///
    /// Parsing never fails: unknown text is an error message.
    fn from_str(reason_str: &str) -> Result<Self, Self::Err> {
        Ok(match reason_str {
            "normal" => ExitReason::Normal,
            "shutdown" => ExitReason::Shutdown,
            "killed" => ExitReason::Killed,
            s if s.starts_with("linked:") => parse_linked(&s["linked:".len()..])
                .unwrap_or_else(|| ExitReason::Error(s.to_string())),
            s => ExitReason::Error(s.to_string()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINKED_ID: &str = "actor-1//worker::default@node-1";

    #[test]
    fn normal_is_neither_error_nor_carries_a_message() {
        let reason = ExitReason::Normal;
        assert!(reason.is_normal());
        assert!(!reason.is_error());
        assert_eq!(reason.error_message(), None);
    }

    #[test]
    fn error_carries_its_message() {
        let reason = ExitReason::Error("test error".to_string());
        assert!(!reason.is_normal());
        assert!(reason.is_error());
        assert_eq!(reason.error_message(), Some("test error"));
    }

    #[test]
    fn linked_reports_the_nested_error() {
        let reason = ExitReason::Linked {
            actor_id: LINKED_ID.to_string(),
            reason: Box::new(ExitReason::Error("nested error".to_string())),
        };
        assert!(!reason.is_normal());
        assert!(reason.is_error());
        assert_eq!(reason.error_message(), Some("nested error"));
    }

    #[test]
    fn proto_conversion_round_trips_every_reason() {
        for reason in [
            ExitReason::Normal,
            ExitReason::Shutdown,
            ExitReason::Killed,
            ExitReason::Error("boom".to_string()),
            ExitReason::Linked {
                actor_id: LINKED_ID.to_string(),
                reason: Box::new(ExitReason::Shutdown),
            },
        ] {
            let details = reason.to_proto_details();
            assert_eq!(ExitReason::from_proto(reason.to_proto(), details.as_ref()), reason);
        }
    }

    #[test]
    fn proto_without_details_uses_defaults() {
        assert_eq!(
            ExitReason::from_proto(ProtoExitReason::ExitReasonUnspecified, None),
            ExitReason::Normal
        );
        assert_eq!(
            ExitReason::from_proto(ProtoExitReason::ExitReasonError, None),
            ExitReason::Error("unknown error".to_string())
        );
        assert_eq!(
            ExitReason::from_proto(ProtoExitReason::ExitReasonLinked, None),
            ExitReason::Linked {
                actor_id: String::new(),
                reason: Box::new(ExitReason::Normal),
            }
        );
    }

    #[test]
    fn parses_wire_format_of_every_reason() {
        assert_eq!("normal".parse(), Ok(ExitReason::Normal));
        assert_eq!("shutdown".parse(), Ok(ExitReason::Shutdown));
        assert_eq!("killed".parse(), Ok(ExitReason::Killed));
        assert_eq!("boom".parse(), Ok(ExitReason::Error("boom".to_string())));
        assert_eq!(
            format!("linked:{LINKED_ID}:boom").parse(),
            Ok(ExitReason::Linked {
                actor_id: LINKED_ID.to_string(),
                reason: Box::new(ExitReason::Error("boom".to_string())),
            })
        );
        assert_eq!(
            "linked:only-two".parse(),
            Ok(ExitReason::Error("linked:only-two".to_string()))
        );
    }
}
