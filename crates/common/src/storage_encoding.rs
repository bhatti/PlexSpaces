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

//! Encodings shared by the storage backends: tenant-safe key segments and SQL placeholders.

/// Encodes `value` as one storage-key segment: everything outside `[A-Za-z0-9_.-]` becomes
/// `%XX`, so a tenant, namespace or key containing a separator or glob character can never form
/// another scope's key. Reverse it with [`decode_key_segment`].
pub fn key_segment(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for b in value.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-') {
            out.push(b as char);
        } else {
            out.push_str(&format!("%{b:02X}"));
        }
    }
    out
}

/// Inverse of [`key_segment`]; `None` when `segment` is not a valid encoding.
pub fn decode_key_segment(segment: &str) -> Option<String> {
    let bytes = segment.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'%' {
            let hex = segment.get(i + 1..i + 3)?;
            out.push(u8::from_str_radix(hex, 16).ok()?);
            i += 3;
        } else {
            out.push(bytes[i]);
            i += 1;
        }
    }
    String::from_utf8(out).ok()
}

/// Rewrites `?` placeholders as `$1, $2, …`, so one statement text written with `?` runs on
/// both SQLite (which takes `?`) and PostgreSQL (which requires numbered parameters).
///
/// Every `?` is a placeholder: statements must not contain a literal `?` (string literal or
/// JSONB operator).
pub fn numbered_placeholders(template: &str) -> String {
    let mut out = String::with_capacity(template.len() + 8);
    let mut n = 0;
    for c in template.chars() {
        if c == '?' {
            n += 1;
            out.push('$');
            out.push_str(&n.to_string());
        } else {
            out.push(c);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::{decode_key_segment, key_segment, numbered_placeholders};

    #[test]
    fn key_segments_round_trip_and_never_contain_separators() {
        for value in ["plain", "a:b", "a#b", "t*[x]", "100%", "päth/ü", ""] {
            let encoded = key_segment(value);
            assert!(!encoded.contains([':', '#', '*', '[', '/']), "{encoded}");
            assert_eq!(decode_key_segment(&encoded).as_deref(), Some(value));
        }
        assert_eq!(key_segment("a:b"), "a%3Ab");
        assert_eq!(decode_key_segment("%zz"), None);
    }

    #[test]
    fn placeholders_are_numbered_in_order() {
        assert_eq!(
            numbered_placeholders("a = ? AND b = ?"),
            "a = $1 AND b = $2"
        );
        assert_eq!(numbered_placeholders("no params"), "no params");
    }
}
