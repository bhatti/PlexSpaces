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

//! The `Content-Disposition` header of a downloaded file.

/// Most characters of the file name that appear in the header.
const MAX_FILE_NAME_CHARS: usize = 200;

/// `Content-Disposition` for downloading a file called `name` (RFC 6266 / RFC 5987).
///
/// # Purpose
/// The name is user-controlled (an uploaded file name, a blob id), so it must never break out of
/// the quoted string or inject header content.
///
/// # Architecture Context
/// Used by every HTTP surface that serves a stored file (the blob REST server, the dashboard
/// download).
///
/// Decision: the last path segment, cut to `MAX_FILE_NAME_CHARS` characters, is sent as an
/// ASCII `filename` fallback and a percent-encoded UTF-8 `filename*`, by one definition for
/// every download surface (docs/security.md, "Rejected alternatives behind the code comments").
///
/// # Examples
/// ```
/// let value = plexspaces_common::attachment_content_disposition("dir/r\u{e9}sum\u{e9}.pdf");
/// assert_eq!(
///     value,
///     "attachment; filename=\"r_sum_.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf"
/// );
/// ```
pub fn attachment_content_disposition(name: &str) -> String {
    let base = name
        .rsplit('/')
        .next()
        .filter(|s| !s.is_empty())
        .unwrap_or("file");
    let base = match base.char_indices().nth(MAX_FILE_NAME_CHARS) {
        Some((end, _)) => &base[..end],
        None => base,
    };
    let fallback: String = base
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || matches!(c, ' ' | '.' | '_' | '-' | '(' | ')') {
                c
            } else {
                '_'
            }
        })
        .collect();
    use std::fmt::Write as _;
    let mut encoded = String::with_capacity(base.len());
    for b in base.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'-' | b'~') {
            encoded.push(b as char);
        } else {
            let _ = write!(encoded, "%{b:02X}");
        }
    }
    format!("attachment; filename=\"{fallback}\"; filename*=UTF-8''{encoded}")
}

#[cfg(test)]
mod tests {
    use super::{attachment_content_disposition as disposition, MAX_FILE_NAME_CHARS};

    #[test]
    fn quotes_and_line_breaks_cannot_break_out_of_the_header() {
        let value = disposition("dir/evil\".txt\r\nSet-Cookie: x=1");
        assert!(value.is_ascii());
        assert!(!value.contains('\r') && !value.contains('\n'));
        assert_eq!(
            value.matches('"').count(),
            2,
            "only the delimiting quotes: {value}"
        );
        let extended = "filename*=UTF-8''evil%22.txt%0D%0ASet-Cookie%3A%20x%3D1";
        assert!(value.contains(extended), "{value}");
    }

    #[test]
    fn a_long_name_is_cut_to_the_cap_on_a_character_boundary() {
        let ascii = disposition(&"a".repeat(MAX_FILE_NAME_CHARS + 50));
        let kept = "a".repeat(MAX_FILE_NAME_CHARS);
        assert_eq!(
            ascii,
            format!("attachment; filename=\"{kept}\"; filename*=UTF-8''{kept}")
        );

        let wide = disposition(&"\u{fc}".repeat(MAX_FILE_NAME_CHARS + 50));
        assert!(wide.is_ascii());
        assert_eq!(
            wide.matches("%C3%BC").count(),
            MAX_FILE_NAME_CHARS,
            "{wide}"
        );
        assert_eq!(wide.matches('_').count(), MAX_FILE_NAME_CHARS, "{wide}");
    }

    #[test]
    fn a_backslash_and_a_semicolon_are_neutralized() {
        let value = disposition("a\\\";b.txt");
        assert_eq!(value.matches('"').count(), 2, "{value}");
        assert!(
            value.starts_with("attachment; filename=\"a___b.txt\""),
            "{value}"
        );
    }

    #[test]
    fn non_ascii_names_use_the_last_segment_and_a_percent_encoded_extended_form() {
        let value = disposition("assets/\u{fc}n\u{ef}.png");
        assert!(
            value.starts_with("attachment; filename=\"_n_.png\""),
            "{value}"
        );
        assert!(
            value.ends_with("filename*=UTF-8''%C3%BCn%C3%AF.png"),
            "{value}"
        );
    }

    #[test]
    fn an_empty_name_or_a_trailing_slash_falls_back_to_file() {
        let expected = "attachment; filename=\"file\"; filename*=UTF-8''file";
        assert_eq!(disposition("assets/"), expected);
        assert_eq!(disposition(""), expected);
    }

    #[test]
    fn a_plain_blob_id_is_kept() {
        let id = "01HZX3K9T0ABCDEFGHJKMNPQRS";
        assert_eq!(
            disposition(id),
            format!("attachment; filename=\"{id}\"; filename*=UTF-8''{id}")
        );
    }
}
