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

//! The `base_url` of a service link holds an origin and an optional path, never a secret.
//!
//! Decision: a userinfo or a query in a link's `base_url` is rejected where the link enters the
//! node and stripped from what a non-system reader is shown, because tenant admins see the URL.
//! The rule uses the same parser as the outbound client (`url::Url::parse`); a secret inside the
//! path is not detected. Rationale: docs/services.md, "Service links and outbound HTTP".

use url::Url;

/// Schemes a service link may use.
const ALLOWED_SCHEMES: [&str; 4] = ["http", "https", "grpc", "grpcs"];

/// Why a `base_url` is not acceptable.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum ServiceLinkUrlError {
    /// The URL does not parse as an absolute URL with a host.
    #[error("base_url must be an absolute URL with a host, such as https://api.example.com")]
    Unparsable,
    /// The scheme is not one of http, https, grpc, grpcs.
    #[error("base_url scheme must be http, https, grpc or grpcs")]
    UnsupportedScheme,
    /// The URL carries `user[:password]@` before the host.
    #[error("base_url must not contain credentials (userinfo); use default_headers or an env var")]
    Userinfo,
    /// The URL carries a `?query` or `#fragment`.
    #[error("base_url must not contain a query or fragment; put it in the request path instead")]
    QueryOrFragment,
}

/// Parses `base_url` the way the outbound client does and applies the scheme and host rules.
fn parse_origin(base_url: &str) -> Result<Url, ServiceLinkUrlError> {
    let url = Url::parse(base_url).map_err(|_| ServiceLinkUrlError::Unparsable)?;
    if !ALLOWED_SCHEMES.contains(&url.scheme()) {
        return Err(ServiceLinkUrlError::UnsupportedScheme);
    }
    if url.host_str().is_none_or(str::is_empty) {
        return Err(ServiceLinkUrlError::Unparsable);
    }
    Ok(url)
}

/// `Ok` when `base_url` is empty (the client skips a link without a URL) or is an http, https,
/// grpc or grpcs URL with a host and neither userinfo nor query nor fragment.
///
/// # Errors
/// A [`ServiceLinkUrlError`] naming the first rule the value breaks.
pub fn validate_service_link_base_url(base_url: &str) -> Result<(), ServiceLinkUrlError> {
    if base_url.is_empty() {
        return Ok(());
    }
    let url = parse_origin(base_url)?;
    if !url.username().is_empty() || url.password().is_some() {
        return Err(ServiceLinkUrlError::Userinfo);
    }
    if url.query().is_some() || url.fragment().is_some() {
        return Err(ServiceLinkUrlError::QueryOrFragment);
    }
    Ok(())
}

/// The canonical `base_url` of a service link: `base_url` trimmed, validated by
/// [`validate_service_link_base_url`] and written back from the parsed URL (lower-case scheme and
/// host, no default port, no trailing slash on a bare origin). An empty value stays empty.
///
/// Decision: a link is STORED in this form at every entry, so readers see the judged string
/// (docs/security.md, "Rejected alternatives behind the code comments").
///
/// # Errors
/// A [`ServiceLinkUrlError`] naming the first rule the value breaks.
pub fn canonical_service_link_base_url(base_url: &str) -> Result<String, ServiceLinkUrlError> {
    let trimmed = base_url.trim();
    validate_service_link_base_url(trimmed)?;
    if trimmed.is_empty() {
        return Ok(String::new());
    }
    Ok(without_userinfo_and_query(trimmed))
}

/// `base_url` without userinfo, query and fragment: what a reader that may not see credentials
/// is shown, built from the parsed URL. A value that passed [`validate_service_link_base_url`]
/// is returned in its parsed form (a bare origin has no trailing slash). A value that does not
/// parse as an allowed URL yields an empty string: nothing unvetted is shown.
pub fn without_userinfo_and_query(base_url: &str) -> String {
    let Ok(url) = parse_origin(base_url) else {
        return String::new();
    };
    let host = url.host_str().unwrap_or_default();
    let port = url.port().map(|p| format!(":{p}")).unwrap_or_default();
    let path = if url.path() == "/" { "" } else { url.path() };
    format!("{}://{host}{port}{path}", url.scheme())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_origin_with_a_path_is_accepted() {
        for url in [
            "https://api.example.com",
            "http://h:8080/v1/",
            "https://a.b/c@d",
            "grpc://h:50051",
            "grpcs://h",
            "",
        ] {
            assert_eq!(validate_service_link_base_url(url), Ok(()), "{url}");
        }
    }

    #[test]
    fn userinfo_is_rejected_including_forms_a_textual_check_misses() {
        for url in [
            "https://user@h",
            "https://user:pw@h:1/p",
            "http://:pw@h",
            "https://u@h?x",
            "https:/u:p@h",
            "https:\\\\u:p@h",
            "grpc://u:p@h",
        ] {
            assert_eq!(
                validate_service_link_base_url(url),
                Err(ServiceLinkUrlError::Userinfo),
                "{url}"
            );
        }
    }

    #[test]
    fn values_that_are_not_an_absolute_url_with_a_host_are_rejected() {
        for url in ["//u:p@h", "plain", "https://", "grpc:/u:p@h"] {
            assert_eq!(
                validate_service_link_base_url(url),
                Err(ServiceLinkUrlError::Unparsable),
                "{url}"
            );
        }
        assert_eq!(
            validate_service_link_base_url("h:80/x"),
            Err(ServiceLinkUrlError::UnsupportedScheme)
        );
    }

    #[test]
    fn a_scheme_outside_the_allowed_set_is_rejected() {
        for url in [
            "u:p@h/x",
            "ftp://h",
            "file:///etc/passwd",
            "javascript:alert(1)",
        ] {
            assert_eq!(
                validate_service_link_base_url(url),
                Err(ServiceLinkUrlError::UnsupportedScheme),
                "{url}"
            );
        }
    }

    #[test]
    fn a_query_or_fragment_is_rejected() {
        for url in [
            "https://h?token=1",
            "https://h/p?k=v",
            "https://h/p#frag",
            "https://h#f",
            "https://h?",
        ] {
            assert_eq!(
                validate_service_link_base_url(url),
                Err(ServiceLinkUrlError::QueryOrFragment),
                "{url}"
            );
        }
    }

    #[test]
    fn stripping_keeps_scheme_host_port_and_path() {
        let cases = [
            (
                "https://user:pw@h:8443/v1/x?token=1#f",
                "https://h:8443/v1/x",
            ),
            ("https://h/p?k=v", "https://h/p"),
            ("https:/u:p@h/p", "https://h/p"),
            ("https:\\\\u:p@h", "https://h"),
            ("https://api.example.com", "https://api.example.com"),
            ("https://h/p@q", "https://h/p@q"),
            ("grpc://u@h:50051", "grpc://h:50051"),
        ];
        for (input, expected) in cases {
            assert_eq!(without_userinfo_and_query(input), expected, "{input}");
        }
    }

    #[test]
    fn the_canonical_form_is_trimmed_validated_and_written_from_the_parsed_url() {
        let cases = [
            ("  https://API.Example.com  ", "https://api.example.com"),
            ("https://api.example.com/", "https://api.example.com"),
            (
                "https://api.example.com:443/v1/",
                "https://api.example.com/v1/",
            ),
            ("http://h:8080/v1", "http://h:8080/v1"),
            ("grpc://h:50051", "grpc://h:50051"),
            ("", ""),
            ("   ", ""),
        ];
        for (input, expected) in cases {
            let canonical = canonical_service_link_base_url(input);
            assert_eq!(canonical.as_deref(), Ok(expected), "{input:?}");
        }
    }

    #[test]
    fn the_canonical_form_refuses_what_validation_refuses() {
        assert_eq!(
            canonical_service_link_base_url(" https://u:p@h "),
            Err(ServiceLinkUrlError::Userinfo)
        );
        assert_eq!(
            canonical_service_link_base_url("https://h?x=1"),
            Err(ServiceLinkUrlError::QueryOrFragment)
        );
        assert_eq!(
            canonical_service_link_base_url("ftp://h"),
            Err(ServiceLinkUrlError::UnsupportedScheme)
        );
    }

    #[test]
    fn a_canonical_value_is_its_own_canonical_form() {
        let once = canonical_service_link_base_url(" HTTPS://Api.Example.com:443/v1/ ").unwrap();
        assert_eq!(
            canonical_service_link_base_url(&once).as_deref(),
            Ok(once.as_str())
        );
    }

    #[test]
    fn a_value_that_is_not_an_allowed_url_shows_nothing() {
        for input in ["no-scheme?x=1", "//u:p@h", "u:p@h/x", "ftp://h", ""] {
            assert_eq!(without_userinfo_and_query(input), "", "{input}");
        }
    }

    #[test]
    fn an_accepted_value_is_unchanged_by_stripping() {
        for url in ["https://api.example.com", "http://h:8080/v1/"] {
            assert_eq!(validate_service_link_base_url(url), Ok(()));
            assert_eq!(without_userinfo_and_query(url), url);
        }
    }
}
