// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! Shared node-address normalization helpers.
//!
//! Node registration, seeded-node connectivity, and remote service dialing all need the
//! same understanding of node address identity. In local deployments the same endpoint
//! often appears as `localhost`, `127.0.0.1`, or `0.0.0.0`, with or without a scheme.
//! These helpers collapse those aliases for identity comparison and also provide a
//! dialable form for client connections. The thin-node id helpers live here too: a thin node
//! has no dialable address, so the id is the one thing that names it.

/// Prefix of every thin-node id; no full node may register an id that starts with it.
pub const THIN_NODE_ID_PREFIX: &str = "thin:";

/// The id the node assigns to a thin client of `tenant_id` that asked for `client_id`.
pub fn thin_node_id(tenant_id: &str, client_id: &str) -> String {
    format!("{THIN_NODE_ID_PREFIX}{tenant_id}:{client_id}")
}

/// Prefix of the synthesized address of a thin node; the address is never dialed.
const THIN_NODE_ADDRESS_PREFIX: &str = "ws://";

/// The address stored for the thin node `node_id` (it has no inbound gRPC endpoint).
pub fn thin_node_address(node_id: &str) -> String {
    format!("{THIN_NODE_ADDRESS_PREFIX}{node_id}")
}

/// Whether `node_id` is a thin-node id; thin nodes are told apart by id, never by address.
pub fn is_thin_node_id(node_id: &str) -> bool {
    node_id.starts_with(THIN_NODE_ID_PREFIX)
}

/// Stands for every loopback alias in a key. The brackets cannot occur in a host name, so a real
/// host named `loopback` never equals `localhost`.
const LOOPBACK_KEY: &str = "[loopback]";

fn canonicalize_host(host: &str) -> String {
    let lower = host.to_ascii_lowercase();
    match lower.as_str() {
        "localhost" | "127.0.0.1" | "0.0.0.0" | "::1" | "[::1]" | "[::]" => {
            LOOPBACK_KEY.to_string()
        }
        // A host with an inner colon is an opaque id (`thin:{tenant}:{client}`), not a DNS
        // name, so its case is significant.
        _ if host.contains(':') && !host.starts_with('[') => host.to_string(),
        // The trailing dot of a fully qualified name names the same host.
        _ => lower.strip_suffix('.').unwrap_or(&lower).to_string(),
    }
}

/// Drops a leading `scheme://` so `ws://thin:a:c1` keeps its id in the key. Only text that is
/// a valid URI scheme before `://` counts, so `host/?x=://victim:9` is not read as `victim:9`.
fn without_any_scheme(address: &str) -> &str {
    match address.split_once("://") {
        Some((scheme, rest)) if is_uri_scheme(scheme) => rest,
        Some(_) | None => address,
    }
}

/// RFC 3986 scheme: ALPHA followed by ALPHA, DIGIT, `+`, `-` or `.`.
fn is_uri_scheme(text: &str) -> bool {
    let mut chars = text.chars();
    chars
        .next()
        .is_some_and(|first| first.is_ascii_alphabetic())
        && chars.all(|c| c.is_ascii_alphanumeric() || matches!(c, '+' | '-' | '.'))
}

fn split_host_port(address: &str) -> (String, String) {
    let trimmed = without_any_scheme(address)
        .split('/')
        .next()
        .unwrap_or(address);

    if let Some(stripped) = trimmed.strip_prefix('[') {
        if let Some((host, remainder)) = stripped.split_once(']') {
            let port = remainder.strip_prefix(':').unwrap_or_default().to_string();
            return (canonicalize_host(&format!("[{}]", host)), port);
        }
    }

    if let Some((host, port)) = trimmed.rsplit_once(':') {
        return (canonicalize_host(host), port.to_string());
    }

    (canonicalize_host(trimmed), String::new())
}

/// Build a stable comparison key for a node address.
pub fn canonical_node_address_key(address: &str) -> String {
    let (host, port) = split_host_port(address);
    if port.is_empty() {
        host
    } else {
        format!("{}:{}", host, port)
    }
}

/// Returns true when two node addresses refer to the same effective endpoint.
pub fn node_addresses_equivalent(left: &str, right: &str) -> bool {
    canonical_node_address_key(left) == canonical_node_address_key(right)
}

/// Normalize a node address into a dialable endpoint on plaintext transport (`http://`).
///
/// This is the *advertised / stored* form of an address; it carries no transport decision.
/// The gRPC connection manager chooses the scheme it actually dials with
/// [`dial_endpoint`] depending on whether TLS is configured, and compares peers with
/// [`canonical_node_address_key`], which ignores the scheme.
pub fn dialable_node_address(address: &str) -> String {
    dial_endpoint(address, false)
}

/// Normalize a node address into the endpoint URI to dial: `https://` when `tls` is true,
/// `http://` otherwise, whatever scheme the input carried.
///
/// Bind addresses like `0.0.0.0` or `[::]` are valid for listeners but not for clients;
/// loopback aliases are rewritten to `localhost`. The scheme follows the transport the caller
/// is going to use rather than the input, so a stored `http://` address cannot silently downgrade
/// a connection manager that has TLS configured.
pub fn dial_endpoint(address: &str, tls: bool) -> String {
    let trimmed = address.trim();
    let without_scheme = trimmed
        .strip_prefix("http://")
        .or_else(|| trimmed.strip_prefix("https://"))
        .unwrap_or(trimmed);

    let (host, rest) = split_host(without_scheme);
    let rewritten = if LOOPBACK_ALIASES
        .iter()
        .any(|alias| host.eq_ignore_ascii_case(alias))
    {
        format!("localhost{rest}")
    } else {
        without_scheme.to_string()
    };

    let scheme = if tls { "https" } else { "http" };
    format!("{scheme}://{rewritten}")
}

/// Hosts that mean "this machine" in a bind or advertised address and are dialed as
/// `localhost`. Only a host equal to one of these is rewritten: `127.0.0.100` is a different
/// address and `0.0.0.0.example.com` a different name.
const LOOPBACK_ALIASES: [&str; 6] = ["0.0.0.0", "127.0.0.1", "[::]", "[::1]", "::", "::1"];

/// Splits `host[:port][/path]` into the host token and the rest, keeping a bracketed IPv6
/// host whole. A bare IPv6 literal (several colons, no brackets) cannot carry a port, so all
/// of it up to a path is the host.
fn split_host(authority_and_path: &str) -> (&str, &str) {
    if authority_and_path.starts_with('[') {
        return match authority_and_path.find(']') {
            // Only ':port' or '/path' may follow the bracket; anything else is not a host.
            Some(end)
                if authority_and_path[end + 1..].is_empty()
                    || authority_and_path[end + 1..].starts_with([':', '/']) =>
            {
                authority_and_path.split_at(end + 1)
            }
            _ => (authority_and_path, ""),
        };
    }
    let end = if authority_and_path.matches(':').count() > 1 {
        authority_and_path
            .find('/')
            .unwrap_or(authority_and_path.len())
    } else {
        authority_and_path
            .find([':', '/'])
            .unwrap_or(authority_and_path.len())
    };
    authority_and_path.split_at(end)
}

/// The gRPC endpoint a node advertises for itself: its configured `grpc_address` (the per-node
/// port) when set, otherwise `listen_addr`, normalized to a dialable endpoint.
///
/// One definition so the node registry entry and every object the node registers on its own
/// behalf (e.g. process groups) carry the same address.
pub fn advertised_grpc_address(config: &plexspaces_proto::node::v1::NodeConfig) -> String {
    let address = if config.grpc_address.is_empty() {
        &config.listen_addr
    } else {
        &config.grpc_address
    };
    dialable_node_address(address)
}

#[cfg(test)]
mod tests {
    use super::{
        advertised_grpc_address, canonical_node_address_key, dial_endpoint, dialable_node_address,
        is_thin_node_id, node_addresses_equivalent, thin_node_address, thin_node_id,
    };

    #[test]
    fn thin_ids_carry_the_prefix_and_are_told_apart_by_id() {
        assert_eq!(thin_node_id("acme", "c1"), "thin:acme:c1");
        assert_eq!(thin_node_id("", "c1"), "thin::c1");
        assert_eq!(thin_node_address("thin:acme:c1"), "ws://thin:acme:c1");
        assert!(is_thin_node_id("thin:acme:c1"));
        assert!(!is_thin_node_id("node-1"));
        assert!(!is_thin_node_id("ws://thin:acme:c1"));
    }

    #[test]
    fn dial_endpoint_scheme_follows_the_transport_not_the_input() {
        for input in ["node:1", "http://node:1", "https://node:1"] {
            assert_eq!(dial_endpoint(input, true), "https://node:1");
            assert_eq!(dial_endpoint(input, false), "http://node:1");
        }
        assert_eq!(dial_endpoint("0.0.0.0:9", true), "https://localhost:9");
    }

    #[test]
    fn only_a_host_equal_to_a_loopback_alias_is_rewritten() {
        for (input, expected) in [
            ("127.0.0.1:9000", "http://localhost:9000"),
            ("127.0.0.1", "http://localhost"),
            ("0.0.0.0:9000/x", "http://localhost:9000/x"),
            ("[::]:9000", "http://localhost:9000"),
            ("[::1]:9000", "http://localhost:9000"),
            ("::1", "http://localhost"),
            ("::", "http://localhost"),
            ("127.0.0.100:9000", "http://127.0.0.100:9000"),
            ("127.0.0.10:9000", "http://127.0.0.10:9000"),
            ("0.0.0.00:9000", "http://0.0.0.00:9000"),
            (
                "0.0.0.0.example.com:9000",
                "http://0.0.0.0.example.com:9000",
            ),
            ("[::1]5:9000", "http://[::1]5:9000"),
            ("::12", "http://::12"),
            ("[::2]:9000", "http://[::2]:9000"),
        ] {
            assert_eq!(dial_endpoint(input, false), expected, "{input}");
        }
    }

    #[test]
    fn canonical_key_ignores_the_scheme() {
        assert_eq!(
            canonical_node_address_key("https://node.example:1"),
            canonical_node_address_key("http://node.example:1")
        );
    }

    #[test]
    fn canonical_key_strips_any_scheme_so_thin_ids_stay_distinct() {
        let first = canonical_node_address_key("ws://thin:a:c1");
        let second = canonical_node_address_key("ws://thin:a:c2");
        assert_ne!(first, second);
        assert_ne!(first, canonical_node_address_key("ws://thin:b:c1"));
        assert_ne!(
            canonical_node_address_key("grpc://node.example:1"),
            canonical_node_address_key("grpc://node.example:2")
        );
        assert_ne!(
            canonical_node_address_key("ws://thin:Tenant:c1"),
            canonical_node_address_key("ws://thin:tenant:c1")
        );
        assert_eq!(
            canonical_node_address_key("grpc://node.example:1"),
            canonical_node_address_key("https://node.example:1")
        );
        assert_eq!(
            canonical_node_address_key("http://node.example:1"),
            canonical_node_address_key("node.example:1")
        );
    }

    #[test]
    fn a_host_named_loopback_is_not_a_loopback_alias_and_alias_case_is_folded() {
        assert_ne!(
            canonical_node_address_key("loopback:8091"),
            canonical_node_address_key("localhost:8091")
        );
        assert_eq!(
            canonical_node_address_key("LOCALHOST:8091"),
            canonical_node_address_key("127.0.0.1:8091")
        );
        assert_eq!(
            canonical_node_address_key("LocalHost:8091"),
            "[loopback]:8091"
        );
    }

    #[test]
    fn a_trailing_dot_is_the_same_host_and_userinfo_is_not_normalised() {
        assert_eq!(
            canonical_node_address_key("node.example.:8091"),
            canonical_node_address_key("NODE.example:8091")
        );
        assert_ne!(
            canonical_node_address_key("user@node.example:8091"),
            canonical_node_address_key("node.example:8091"),
            "an address with userinfo is a different key, so it never merges with a bare host"
        );
    }

    #[test]
    fn only_a_real_scheme_prefix_is_stripped() {
        // The text before `://` must be ALPHA *(ALPHA / DIGIT / "+" / "-" / ".") to count.
        for hostile in [
            "evil.example/?x=://victim:9000",
            "evil.example:80/a://victim:9000",
            "a b://victim:9000",
            "1http://victim:9000",
            "://victim:9000",
            "user@evil:1?next=://victim:9000",
        ] {
            assert_ne!(
                canonical_node_address_key(hostile),
                canonical_node_address_key("victim:9000"),
                "{hostile}"
            );
        }
        assert_eq!(
            canonical_node_address_key("evil.example/?x=://victim:9000"),
            "evil.example"
        );
        assert_eq!(
            canonical_node_address_key("a1+b-c.d://victim:9000"),
            canonical_node_address_key("victim:9000")
        );
    }

    #[test]
    fn advertised_address_prefers_grpc_address_over_listen_addr() {
        let mut config = plexspaces_proto::node::v1::NodeConfig {
            listen_addr: "0.0.0.0:8000".to_string(),
            ..Default::default()
        };
        assert_eq!(advertised_grpc_address(&config), "http://localhost:8000");
        config.grpc_address = "node.example:9000".to_string();
        assert_eq!(advertised_grpc_address(&config), "http://node.example:9000");
    }

    #[test]
    fn canonical_key_normalizes_loopback_aliases() {
        assert_eq!(
            canonical_node_address_key("localhost:8091"),
            canonical_node_address_key("http://127.0.0.1:8091")
        );
        assert_eq!(
            canonical_node_address_key("0.0.0.0:8091"),
            canonical_node_address_key("http://localhost:8091")
        );
    }

    #[test]
    fn address_equivalence_matches_loopback_variants() {
        assert!(node_addresses_equivalent(
            "localhost:8091",
            "http://0.0.0.0:8091"
        ));
        assert!(node_addresses_equivalent(
            "http://127.0.0.1:8093",
            "0.0.0.0:8093"
        ));
        assert!(!node_addresses_equivalent(
            "http://127.0.0.1:8093",
            "http://127.0.0.1:8094"
        ));
    }

    #[test]
    fn dialable_address_rewrites_loopback_bind_hosts() {
        assert_eq!(
            dialable_node_address("http://0.0.0.0:8093"),
            "http://localhost:8093"
        );
        assert_eq!(
            dialable_node_address("127.0.0.1:8094"),
            "http://localhost:8094"
        );
        assert_eq!(
            dialable_node_address("https://node.example:8095"),
            "http://node.example:8095"
        );
    }
}
