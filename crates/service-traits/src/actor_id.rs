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

//! Structured actor identity.
//!
//! `ActorId` is constructed from validated fields and owns the canonical
//! string form `{name}//{actor_type}::{namespace}@{node_id}`.
//! Parsing is limited to canonical deserialization boundaries.

use plexspaces_proto::common::v1::ActorId as ProtoActorId;
use plexspaces_proto::common::v1::ActorIdentity as ProtoActorIdentity;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::borrow::Borrow;
use std::fmt;
use std::hash::{Hash, Hasher};
use std::ops::Deref;
use std::sync::Arc;

use crate::{TEMP_SENDER_ACTOR_TYPE, TEMP_SENDER_PREFIX};

const NAME_PATTERN: &str = "^[a-zA-Z0-9][a-zA-Z0-9_-]*$";
const ACTOR_TYPE_PATTERN: &str = "^[a-zA-Z][a-zA-Z0-9_-]*$";
const NAME_MAX_LEN: usize = 128;
const ACTOR_TYPE_MAX_LEN: usize = 128;

/// Errors raised while constructing or restoring an [`ActorId`].
#[derive(Debug, Clone, thiserror::Error, PartialEq, Eq)]
pub enum ActorIdError {
    /// Actor name does not satisfy the canonical validation rules.
    #[error("Invalid actor name '{0}': must match {NAME_PATTERN} (max {NAME_MAX_LEN} chars)")]
    InvalidName(String),

    /// Actor type does not satisfy the same rules as `plexspaces.common.v1.ActorIdentity.actor_type`.
    #[error("Invalid actor_type '{0}': must match {ACTOR_TYPE_PATTERN} (max {ACTOR_TYPE_MAX_LEN} chars)")]
    InvalidActorType(String),

    /// One of the required fields is empty.
    #[error("Missing required field: {0}")]
    MissingField(&'static str),

    /// The canonical string representation is malformed.
    #[error("Invalid canonical format: {0}")]
    InvalidFormat(String),
}

impl ActorIdError {
    /// Returns the proto error code corresponding to this error variant.
    pub fn code(&self) -> plexspaces_proto::actor::v1::ActorIdErrorCode {
        use plexspaces_proto::actor::v1::ActorIdErrorCode;
        match self {
            ActorIdError::InvalidName(_) => ActorIdErrorCode::ActorIdErrorInvalidName,
            ActorIdError::InvalidActorType(_) => ActorIdErrorCode::ActorIdErrorInvalidActorType,
            ActorIdError::MissingField(_) => ActorIdErrorCode::ActorIdErrorMissingField,
            ActorIdError::InvalidFormat(_) => ActorIdErrorCode::ActorIdErrorInvalidFormat,
        }
    }
}

/// Structured actor identity.
///
/// One shared allocation holds the canonical string; the four parts are slices of it at stored
/// offsets. Cloning is a reference-count increment and parsing a canonical string is one
/// allocation, because an id is cloned and re-read at every hop of a send.
#[derive(Clone, Debug)]
pub struct ActorId {
    canonical: Arc<str>,
    /// Byte offset where `actor_type` starts (after `name//`).
    type_start: u32,
    /// Byte offset where `namespace` starts (after `actor_type::`).
    namespace_start: u32,
    /// Byte offset where `node_id` starts (after `namespace@`).
    node_start: u32,
}

impl ActorId {
    /// Build a new structured actor ID.
    pub fn new(
        name: impl AsRef<str>,
        actor_type: impl AsRef<str>,
        namespace: impl AsRef<str>,
        node_id: impl AsRef<str>,
    ) -> Result<Self, ActorIdError> {
        Self::from_pieces(
            &[name.as_ref()],
            actor_type.as_ref(),
            namespace.as_ref(),
            node_id.as_ref(),
        )
    }

    /// Builds the canonical string once from `name_pieces` (joined, so a composed name needs no
    /// intermediate string) and validates the parts as they sit in it.
    fn from_pieces(
        name_pieces: &[&str],
        actor_type: &str,
        namespace: &str,
        node_id: &str,
    ) -> Result<Self, ActorIdError> {
        let name_len: usize = name_pieces.iter().map(|piece| piece.len()).sum();
        let mut canonical = String::with_capacity(
            name_len + actor_type.len() + namespace.len() + node_id.len() + 5,
        );
        for piece in name_pieces {
            canonical.push_str(piece);
        }
        canonical.push_str("//");
        let type_start = canonical.len();
        canonical.push_str(actor_type);
        canonical.push_str("::");
        let namespace_start = canonical.len();
        canonical.push_str(namespace);
        canonical.push('@');
        let node_start = canonical.len();
        canonical.push_str(node_id);
        validate_parts(&canonical[..name_len], actor_type, namespace, node_id)?;
        Ok(Self::from_validated(
            canonical.into(),
            type_start,
            namespace_start,
            node_start,
        ))
    }

    /// Wraps a canonical string whose parts were validated and whose offsets match its layout.
    fn from_validated(
        canonical: Arc<str>,
        type_start: usize,
        namespace_start: usize,
        node_start: usize,
    ) -> Self {
        Self {
            canonical,
            type_start: offset(type_start),
            namespace_start: offset(namespace_start),
            node_start: offset(node_start),
        }
    }

    /// Build an [`ActorId`] from declaration-time [`ProtoActorIdentity`] plus namespace and node.
    pub fn from_actor_identity(
        identity: &ProtoActorIdentity,
        namespace: impl AsRef<str>,
        node_id: impl AsRef<str>,
    ) -> Result<Self, ActorIdError> {
        Self::new(&identity.name, &identity.actor_type, namespace, node_id)
    }

    /// Validates `name` and `actor_type` the same way as constructing an [`ActorId`] (aligned with buf rules on `ActorIdentity`).
    pub fn validate_proto_actor_identity(
        identity: &ProtoActorIdentity,
    ) -> Result<(), ActorIdError> {
        validate_name(&identity.name)?;
        validate_actor_type(&identity.actor_type)?;
        Ok(())
    }

    /// Restore an actor ID from its canonical string representation.
    pub fn from_canonical(canonical: &str) -> Result<Self, ActorIdError> {
        let parts = split_canonical(canonical)?;
        // The parts are the input without its separators, so the input is already canonical.
        let type_start = parts.name.len() + 2;
        let namespace_start = type_start + parts.actor_type.len() + 2;
        let node_start = namespace_start + parts.namespace.len() + 1;
        Ok(Self::from_validated(
            canonical.into(),
            type_start,
            namespace_start,
            node_start,
        ))
    }

    /// The namespace of a canonical id string, validated like [`Self::from_canonical`] but
    /// without allocating. For checks that read one part of an id they do not keep.
    pub fn canonical_namespace(canonical: &str) -> Result<&str, ActorIdError> {
        split_canonical(canonical).map(|parts| parts.namespace)
    }

    /// Convert a proto actor ID into the Rust representation.
    pub fn from_proto(proto: &ProtoActorId) -> Result<Self, ActorIdError> {
        Self::new(
            &proto.name,
            &proto.actor_type,
            &proto.namespace,
            &proto.node_id,
        )
    }

    /// Convert this actor ID to the proto representation.
    pub fn to_proto(&self) -> ProtoActorId {
        ProtoActorId {
            name: self.name().to_string(),
            actor_type: self.actor_type().to_string(),
            namespace: self.namespace().to_string(),
            node_id: self.node_id().to_string(),
        }
    }

    /// User-specified actor name.
    pub fn name(&self) -> &str {
        &self.canonical[..self.type_start as usize - 2]
    }

    /// Registered actor type.
    pub fn actor_type(&self) -> &str {
        &self.canonical[self.type_start as usize..self.namespace_start as usize - 2]
    }

    /// Actor namespace.
    pub fn namespace(&self) -> &str {
        &self.canonical[self.namespace_start as usize..self.node_start as usize - 1]
    }

    /// Hosting node identifier.
    pub fn node_id(&self) -> &str {
        &self.canonical[self.node_start as usize..]
    }

    /// Returns true when this actor's node_id resolves to the given node.
    ///
    /// An actor is considered on `node_id` if its node_id matches exactly.
    pub fn is_on_node(&self, node_id: &str) -> bool {
        self.node_id() == node_id
    }

    /// Canonical string form.
    pub fn as_str(&self) -> &str {
        &self.canonical
    }

    /// Return a cloned actor ID with a different node ID.
    pub fn with_node_id(&self, node_id: impl AsRef<str>) -> Result<Self, ActorIdError> {
        Self::new(self.name(), self.actor_type(), self.namespace(), node_id)
    }

    /// Create a temporary sender actor identity used by ask/reply routing.
    pub fn temporary_sender(
        correlation_id: impl AsRef<str>,
        namespace: impl AsRef<str>,
        node_id: impl AsRef<str>,
    ) -> Result<Self, ActorIdError> {
        Self::from_pieces(
            &[TEMP_SENDER_PREFIX, "_", correlation_id.as_ref()],
            TEMP_SENDER_ACTOR_TYPE,
            namespace.as_ref(),
            node_id.as_ref(),
        )
    }

    /// Returns true when this actor ID represents a temporary sender actor.
    pub fn is_temporary_sender(&self) -> bool {
        self.actor_type() == TEMP_SENDER_ACTOR_TYPE
            && self
                .name()
                .strip_prefix(TEMP_SENDER_PREFIX)
                .is_some_and(|rest| rest.starts_with('_'))
    }
}

/// The four parts of a canonical id string, validated.
struct CanonicalParts<'a> {
    name: &'a str,
    actor_type: &'a str,
    namespace: &'a str,
}

/// Splits `{name}//{actor_type}::{namespace}@{node_id}`: the last `@` ends the namespace, the
/// first `//` ends the name and the first `::` after it ends the type, so a namespace may hold
/// any of those separators.
fn split_canonical(canonical: &str) -> Result<CanonicalParts<'_>, ActorIdError> {
    let (before_node, node_id) = canonical
        .rsplit_once('@')
        .ok_or_else(|| ActorIdError::InvalidFormat(format!("missing @ in '{canonical}'")))?;
    let (name, after_name) = before_node
        .split_once("//")
        .ok_or_else(|| ActorIdError::InvalidFormat(format!("missing // in '{canonical}'")))?;
    let (actor_type, namespace) = after_name
        .split_once("::")
        .ok_or_else(|| ActorIdError::InvalidFormat(format!("missing :: in '{canonical}'")))?;
    validate_parts(name, actor_type, namespace, node_id)?;
    Ok(CanonicalParts {
        name,
        actor_type,
        namespace,
    })
}

fn validate_parts(
    name: &str,
    actor_type: &str,
    namespace: &str,
    node_id: &str,
) -> Result<(), ActorIdError> {
    validate_name(name)?;
    validate_actor_type(actor_type)?;
    validate_required("namespace", namespace)?;
    validate_required("node_id", node_id)?;
    // The last `@` ends the namespace, so a node id with one would parse back as a different id.
    if node_id.contains('@') {
        return Err(ActorIdError::InvalidFormat(format!(
            "node_id '{node_id}' must not contain '@'"
        )));
    }
    Ok(())
}

/// An id longer than `u32::MAX` bytes cannot be built: the name and type are capped and the
/// namespace and node id come from configuration, so the cap is a bug guard, not a limit.
fn offset(position: usize) -> u32 {
    u32::try_from(position).expect("actor id offset fits in u32")
}

fn validate_required(field: &'static str, value: &str) -> Result<(), ActorIdError> {
    if value.is_empty() {
        Err(ActorIdError::MissingField(field))
    } else {
        Ok(())
    }
}

fn validate_name(name: &str) -> Result<(), ActorIdError> {
    if name.len() > NAME_MAX_LEN {
        return Err(ActorIdError::InvalidName(name.to_string()));
    }
    let mut chars = name.chars();
    let Some(first) = chars.next() else {
        return Err(ActorIdError::InvalidName(name.to_string()));
    };

    if !first.is_ascii_alphanumeric() {
        return Err(ActorIdError::InvalidName(name.to_string()));
    }

    if chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
        Ok(())
    } else {
        Err(ActorIdError::InvalidName(name.to_string()))
    }
}

fn validate_actor_type(actor_type: &str) -> Result<(), ActorIdError> {
    validate_required("actor_type", actor_type)?;
    if actor_type.len() > ACTOR_TYPE_MAX_LEN {
        return Err(ActorIdError::InvalidActorType(actor_type.to_string()));
    }
    let mut chars = actor_type.chars();
    let Some(first) = chars.next() else {
        return Err(ActorIdError::InvalidActorType(actor_type.to_string()));
    };
    if !first.is_ascii_alphabetic() {
        return Err(ActorIdError::InvalidActorType(actor_type.to_string()));
    }
    if !chars.all(|ch| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_') {
        return Err(ActorIdError::InvalidActorType(actor_type.to_string()));
    }
    Ok(())
}

/// Sanitize an application name into a lowercase slug usable as a prefix for `actor_type` segments.
fn wasm_application_slug_base(app_name: &str) -> String {
    let mut slug: String = app_name
        .chars()
        .map(|c| match c {
            'a'..='z' | '0'..='9' | '-' | '_' => c,
            'A'..='Z' => c.to_ascii_lowercase(),
            _ => '_',
        })
        .collect();
    while slug.contains("__") {
        slug = slug.replace("__", "_");
    }
    slug = slug.trim_matches('_').to_string();
    if slug.is_empty() {
        slug = "wasm".into();
    }
    let first = slug.chars().next().expect("non-empty slug");
    if !first.is_ascii_lowercase() {
        slug = format!("app_{slug}");
    }
    slug
}

fn clamp_valid_actor_type_slug(mut slug: String, fallback: &'static str) -> String {
    if slug.len() > ACTOR_TYPE_MAX_LEN {
        slug.truncate(ACTOR_TYPE_MAX_LEN);
        while !slug.is_empty() && validate_actor_type(&slug).is_err() {
            slug.pop();
        }
    }
    if validate_actor_type(&slug).is_err() {
        return fallback.to_string();
    }
    slug
}

/// Stable behavior-class slug for a leaf WASM worker when no supervisor tree is configured.
///
/// The result matches `validate_actor_type` so it can be placed in [`ProtoActorIdentity::actor_type`].
/// Distinct from [`wasm_root_supervisor_actor_type_from_application_name`] (root supervisor process).
pub fn wasm_worker_actor_type_from_application_name(app_name: &str) -> String {
    let mut slug = wasm_application_slug_base(app_name);
    if !slug.ends_with("_wasm") {
        slug.push_str("_wasm");
    }
    clamp_valid_actor_type_slug(slug, "wasm_app")
}

/// Behavior-class / `actor_type` segment for the auto-created **root** WASM supervisor process.
///
/// Uses a dedicated `*_supervisor` suffix so it never collides with leaf worker classes such as
/// [`wasm_worker_actor_type_from_application_name`]. The supervisor's **instance `name`** is still
/// chosen separately (typically a fresh id) so it does not overlap declared child `ActorIdentity.name`
/// values from config.
pub fn wasm_root_supervisor_actor_type_from_application_name(app_name: &str) -> String {
    let mut slug = wasm_application_slug_base(app_name);
    if slug.ends_with("_wasm") {
        slug = slug.trim_end_matches("_wasm").to_string();
    }
    if !slug.ends_with("_supervisor") {
        slug.push_str("_supervisor");
    }
    clamp_valid_actor_type_slug(slug, "wasm_supervisor")
}

impl Hash for ActorId {
    fn hash<H: Hasher>(&self, state: &mut H) {
        self.canonical.hash(state);
    }
}

impl PartialEq for ActorId {
    fn eq(&self, other: &Self) -> bool {
        self.canonical == other.canonical
    }
}

impl Eq for ActorId {}

impl PartialOrd for ActorId {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for ActorId {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        self.canonical.cmp(&other.canonical)
    }
}

impl fmt::Display for ActorId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.canonical)
    }
}

impl AsRef<str> for ActorId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl Deref for ActorId {
    type Target = str;

    fn deref(&self) -> &Self::Target {
        self.as_str()
    }
}

impl Borrow<str> for ActorId {
    fn borrow(&self) -> &str {
        self.as_str()
    }
}

impl From<ActorId> for String {
    fn from(value: ActorId) -> Self {
        value.canonical.to_string()
    }
}

impl From<String> for ActorId {
    fn from(value: String) -> Self {
        match Self::from_canonical(&value) {
            Ok(actor_id) => actor_id,
            Err(error) => panic!("invalid canonical ActorId '{value}': {error}"),
        }
    }
}

impl From<&str> for ActorId {
    fn from(value: &str) -> Self {
        Self::from(value.to_string())
    }
}

impl PartialEq<str> for ActorId {
    fn eq(&self, other: &str) -> bool {
        &*self.canonical == other
    }
}

impl PartialEq<String> for ActorId {
    fn eq(&self, other: &String) -> bool {
        *self.canonical == **other
    }
}

impl Serialize for ActorId {
    fn serialize<S>(&self, serializer: S) -> Result<S::Ok, S::Error>
    where
        S: Serializer,
    {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for ActorId {
    fn deserialize<D>(deserializer: D) -> Result<Self, D::Error>
    where
        D: Deserializer<'de>,
    {
        let canonical = String::deserialize(deserializer)?;
        Self::from_canonical(&canonical).map_err(serde::de::Error::custom)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CASES: [(&str, &str, &str, &str); 3] = [
        ("worker-1", "Counter", "ns", "node-a"),
        ("a", "t", "tenant/app", "n"),
        // A namespace may hold separators: only the first `//` and the last `@` split an id.
        ("w_2", "Type_x-1", "a::b@c", "node"),
    ];

    #[test]
    fn a_node_id_with_an_at_sign_is_rejected_because_it_would_not_parse_back() {
        assert!(matches!(
            ActorId::new("W", "T", "x", "node@host"),
            Err(ActorIdError::InvalidFormat(_))
        ));
        // The same text as a canonical string parses as namespace `x@node`, node `host`.
        let parsed = ActorId::from_canonical("W//T::x@node@host").unwrap();
        assert_eq!((parsed.namespace(), parsed.node_id()), ("x@node", "host"));
    }

    #[test]
    fn parts_round_trip_through_canonical_form() {
        for (name, actor_type, namespace, node_id) in CASES {
            let built = ActorId::new(name, actor_type, namespace, node_id).expect("valid parts");
            let canonical = format!("{name}//{actor_type}::{namespace}@{node_id}");
            assert_eq!(built.as_str(), canonical);
            assert_eq!(built.to_string(), canonical);

            let parsed = ActorId::from_canonical(&canonical).expect("canonical parses");
            assert_eq!(parsed, built);
            assert_eq!(parsed.as_str(), canonical);
        }
    }

    #[test]
    fn accessors_return_the_parts_a_parse_of_the_canonical_form_finds() {
        let id = ActorId::new("worker-1", "Counter", "ns", "node-a").unwrap();
        assert_eq!(
            (id.name(), id.actor_type(), id.namespace(), id.node_id()),
            ("worker-1", "Counter", "ns", "node-a")
        );
        let parsed = ActorId::from_canonical("a//t::x@y@z").unwrap();
        assert_eq!(
            (
                parsed.name(),
                parsed.actor_type(),
                parsed.namespace(),
                parsed.node_id()
            ),
            ("a", "t", "x@y", "z")
        );
    }

    #[test]
    fn canonical_namespace_reads_one_part_and_rejects_what_from_canonical_rejects() {
        assert_eq!(
            ActorId::canonical_namespace("w//T::a::b@c@n").unwrap(),
            "a::b@c"
        );
        for bad in ["", "w//T::ns", "-w//T::ns@n", "w//T::@n"] {
            assert_eq!(
                ActorId::canonical_namespace(bad).unwrap_err(),
                ActorId::from_canonical(bad).unwrap_err()
            );
        }
    }

    #[test]
    fn clone_shares_the_canonical_string() {
        let id = ActorId::new("worker-1", "Counter", "ns", "node-a").unwrap();
        let copy = id.clone();
        assert!(std::ptr::eq(id.as_str(), copy.as_str()));
    }

    #[test]
    fn invalid_canonical_strings_are_rejected_like_invalid_parts() {
        for bad in [
            "",
            "no-separators",
            "a//t::ns",
            "a//t@node",
            "a::t@node",
            "//t::ns@node",
            "a//::ns@node",
            "a//t::@node",
            "a//t::ns@",
            "-a//t::ns@node",
            "a//1t::ns@node",
            "a b//t::ns@node",
        ] {
            assert!(
                ActorId::from_canonical(bad).is_err(),
                "{bad:?} must be rejected"
            );
        }
        assert_eq!(
            ActorId::from_canonical("a//t::ns@").unwrap_err(),
            ActorId::new("a", "t", "ns", "").unwrap_err()
        );
        let too_long = "n".repeat(NAME_MAX_LEN + 1);
        assert!(ActorId::new(&too_long, "t", "ns", "node").is_err());
    }

    #[test]
    fn proto_round_trip_keeps_every_part() {
        let id = ActorId::new("worker-1", "Counter", "ns", "node-a").unwrap();
        assert_eq!(ActorId::from_proto(&id.to_proto()).unwrap(), id);
    }

    #[test]
    fn deserialize_parses_the_canonical_string() {
        use serde::de::value::{Error, StrDeserializer};
        use serde::de::IntoDeserializer;
        let from: StrDeserializer<Error> = "worker-1//Counter::ns@node-a".into_deserializer();
        let id = ActorId::deserialize(from).expect("canonical string");
        assert_eq!(
            id,
            ActorId::new("worker-1", "Counter", "ns", "node-a").unwrap()
        );
        let bad: StrDeserializer<Error> = "not-an-id".into_deserializer();
        assert!(ActorId::deserialize(bad).is_err());
    }

    #[test]
    fn with_node_id_replaces_only_the_node() {
        let id = ActorId::new("worker-1", "Counter", "ns", "node-a").unwrap();
        let moved = id.with_node_id("node-b").unwrap();
        assert_eq!(moved.as_str(), "worker-1//Counter::ns@node-b");
        assert!(moved.is_on_node("node-b") && !moved.is_on_node("node-a"));
    }

    #[test]
    fn temporary_sender_is_recognised_only_by_prefix_and_type() {
        let temp = ActorId::temporary_sender("01ARZ", "ns", "node").unwrap();
        assert!(temp.is_temporary_sender());
        let prefix_only = ActorId::new(
            format!("{TEMP_SENDER_PREFIX}x"),
            TEMP_SENDER_ACTOR_TYPE,
            "ns",
            "node",
        )
        .unwrap();
        assert!(
            !prefix_only.is_temporary_sender(),
            "the prefix must be followed by an underscore"
        );
        let other_type =
            ActorId::new(format!("{TEMP_SENDER_PREFIX}_x"), "Other", "ns", "node").unwrap();
        assert!(!other_type.is_temporary_sender());
    }
}
