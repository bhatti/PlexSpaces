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

//! The reverse proxies whose `X-Forwarded-For` header the node trusts.
//!
//! ## Purpose
//! `SecurityConfig.trusted_proxies` lists IP addresses and CIDR ranges. The release validator and
//! the failed-auth limiter both read it through [`TrustedProxies`], so an entry is accepted or
//! refused by one parser.

use std::net::IpAddr;
use std::str::FromStr;

use ipnet::IpNet;

/// A `trusted_proxies` entry that is neither an IP address nor a CIDR range.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("trusted proxy {0:?} is neither an IP address nor a CIDR range")]
pub struct InvalidTrustedProxy(pub String);

/// The set of trusted proxy networks. An address is inside the set when any entry contains it.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct TrustedProxies {
    networks: Vec<IpNet>,
}

impl TrustedProxies {
    /// Parses `entries`, each an IP address (a host network) or a CIDR range.
    ///
    /// # Errors
    /// [`InvalidTrustedProxy`] naming the first entry that is neither.
    pub fn parse(entries: &[String]) -> Result<Self, InvalidTrustedProxy> {
        let networks = entries
            .iter()
            .map(|entry| {
                let entry = entry.trim();
                IpNet::from_str(entry)
                    .or_else(|_| IpAddr::from_str(entry).map(IpNet::from))
                    .map_err(|_| InvalidTrustedProxy(entry.to_string()))
            })
            .collect::<Result<_, _>>()?;
        Ok(Self { networks })
    }

    /// Whether no proxy is trusted.
    pub fn is_empty(&self) -> bool {
        self.networks.is_empty()
    }

    /// Whether `addr` is inside a trusted network. An IPv4-mapped IPv6 address is checked as the
    /// IPv4 address it carries, so a dual-stack socket matches an IPv4 entry.
    pub fn contains(&self, addr: IpAddr) -> bool {
        let addr = canonical_ip(addr);
        self.networks.iter().any(|network| network.contains(&addr))
    }
}

/// An IPv4-mapped IPv6 address as the IPv4 address it carries; any other address unchanged.
pub fn canonical_ip(addr: IpAddr) -> IpAddr {
    match addr {
        IpAddr::V6(v6) => v6.to_ipv4_mapped().map_or(addr, IpAddr::V4),
        v4 => v4,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn proxies(entries: &[&str]) -> TrustedProxies {
        let entries: Vec<String> = entries.iter().map(|e| e.to_string()).collect();
        TrustedProxies::parse(&entries).unwrap()
    }

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    #[test]
    fn an_empty_list_trusts_nothing() {
        let none = proxies(&[]);
        assert!(none.is_empty());
        assert!(!none.contains(ip("10.0.0.1")));
    }

    #[test]
    fn a_single_address_trusts_only_that_address() {
        let set = proxies(&["10.0.0.5", "2001:db8::1"]);
        assert!(set.contains(ip("10.0.0.5")) && set.contains(ip("2001:db8::1")));
        assert!(!set.contains(ip("10.0.0.6")) && !set.contains(ip("2001:db8::2")));
    }

    #[test]
    fn an_ipv4_range_contains_its_members_only() {
        let set = proxies(&["10.0.0.0/8"]);
        assert!(set.contains(ip("10.255.0.1")));
        assert!(!set.contains(ip("11.0.0.1")));
    }

    #[test]
    fn an_ipv6_range_contains_its_members_only() {
        let set = proxies(&["2001:db8::/32"]);
        assert!(set.contains(ip("2001:db8:ffff::1")));
        assert!(!set.contains(ip("2001:db9::1")));
    }

    #[test]
    fn an_ipv4_mapped_address_matches_an_ipv4_entry() {
        let set = proxies(&["10.0.0.0/8"]);
        assert!(set.contains(ip("::ffff:10.1.2.3")));
        assert!(!set.contains(ip("::ffff:11.1.2.3")));
    }

    #[test]
    fn only_an_ipv4_mapped_address_is_rewritten() {
        assert_eq!(canonical_ip(ip("::ffff:203.0.113.9")), ip("203.0.113.9"));
        assert_eq!(canonical_ip(ip("2001:db8::1")), ip("2001:db8::1"));
        assert_eq!(canonical_ip(ip("10.0.0.1")), ip("10.0.0.1"));
    }

    #[test]
    fn an_entry_that_is_neither_an_address_nor_a_range_is_refused() {
        for bad in [
            "proxy.example.com",
            "10.0.0.0/33",
            "",
            "10.0.0",
            "not an ip/8",
        ] {
            let err =
                TrustedProxies::parse(&["10.0.0.1".to_string(), bad.to_string()]).unwrap_err();
            assert_eq!(err, InvalidTrustedProxy(bad.to_string()));
        }
    }
}
