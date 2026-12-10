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

//! Serde helper of the generated `JwtClaims`.

use serde::{Deserialize, Deserializer};

/// Deserializes the `aud` claim per RFC 7519: a single string or an array of strings.
///
/// An empty string is no audience.
pub fn deserialize_aud<'de, D>(deserializer: D) -> Result<Vec<String>, D::Error>
where
    D: Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum AudValue {
        Single(String),
        Multiple(Vec<String>),
    }
    match AudValue::deserialize(deserializer)? {
        AudValue::Single(s) => Ok(if s.is_empty() { vec![] } else { vec![s] }),
        AudValue::Multiple(v) => Ok(v),
    }
}

#[cfg(test)]
mod tests {
    use crate::security::v1::JwtClaims;

    #[test]
    fn aud_is_one_string_or_an_array_and_an_empty_one_is_none() {
        let parse = |aud: &str| {
            let json = format!(r#"{{"sub":"u","exp":2,"iat":1,"aud":{aud}}}"#);
            serde_json::from_str::<JwtClaims>(&json).unwrap().aud
        };
        assert_eq!(parse(r#""api""#), vec!["api"]);
        assert_eq!(parse(r#"["a","b"]"#), vec!["a", "b"]);
        assert!(parse(r#""""#).is_empty());
    }

    #[test]
    fn missing_optional_claims_default_and_empty_ones_are_not_serialized() {
        let claims: JwtClaims = serde_json::from_str(r#"{"sub":"u","exp":2,"iat":1}"#).unwrap();
        assert_eq!(
            (
                claims.tenant_id.as_str(),
                claims.is_admin,
                claims.jti.as_deref()
            ),
            ("", false, None)
        );
        let json = serde_json::to_value(&claims).unwrap();
        assert!(
            json.get("aud").is_none() && json.get("jti").is_none(),
            "{json}"
        );
        let missing = serde_json::from_str::<JwtClaims>(r#"{"exp":2,"iat":1}"#).unwrap_err();
        assert!(
            missing.to_string().contains("sub"),
            "sub is required: {missing}"
        );
    }
}
