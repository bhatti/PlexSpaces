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

//! HTML pages and embedded static assets.
//!
//! These handlers touch no service state: they only serve files compiled into the binary, so
//! they are kept apart from the API handlers that need the gateway state.

use axum::{
    extract::Path,
    http::header,
    response::{Html, Response},
};

/// Home page handler
pub(super) async fn home_page() -> Html<&'static str> {
    Html(include_str!("../../static/dashboard/home.html"))
}

/// Fills `placeholder` in `template` with `value`, escaped for where the placeholder sits: a
/// placeholder inside a single-quoted script string (`':node_id'`) gets a JS string escape, every
/// other one (element text) an HTML escape. The pages are public and `value` is a path segment
/// the visitor chose, so it is never inserted as it came.
///
/// Decision: escape at the substitution point, by context (docs/security.md, "Dashboard
/// pages"). Rejected alternative: refusing odd ids, which would also hide pages of legitimate
/// ids that contain punctuation.
fn fill_template(template: &str, placeholder: &str, value: &str) -> String {
    let in_script = format!("'{placeholder}'");
    template
        .replace(&in_script, &format!("'{}'", escape_js_string(value)))
        .replace(placeholder, &escape_html(value))
}

/// `value` as element text or an attribute value: the five HTML-significant characters become
/// character references.
fn escape_html(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        match c {
            '&' => escaped.push_str("&amp;"),
            '<' => escaped.push_str("&lt;"),
            '>' => escaped.push_str("&gt;"),
            '"' => escaped.push_str("&quot;"),
            '\'' => escaped.push_str("&#39;"),
            _ => escaped.push(c),
        }
    }
    escaped
}

/// `value` as the body of a single-quoted JS string inside a `<script>` element: every
/// character but ASCII letters, digits, `-`, `_` and `.` becomes a `\u{..}` escape, so neither a
/// quote, a backslash, a line terminator nor `</script>` can end the string or the element, and
/// no `:` is left to match a placeholder again.
fn escape_js_string(value: &str) -> String {
    let mut escaped = String::with_capacity(value.len());
    for c in value.chars() {
        if c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.') {
            escaped.push(c);
        } else {
            escaped.push_str(&format!("\\u{{{:x}}}", c as u32));
        }
    }
    escaped
}

/// Node detail page handler
pub(super) async fn node_page(Path(node_id): Path<String>) -> Html<String> {
    let template = include_str!("../../static/dashboard/node.html");
    Html(fill_template(template, ":node_id", &node_id))
}

/// Global metrics page (uses local node).
pub(super) async fn metrics_page_local() -> Html<String> {
    let template = include_str!("../../static/dashboard/metrics.html");
    Html(fill_template(template, ":node_id", "local"))
}

/// Metrics detail page handler for a specific node.
pub(super) async fn metrics_page(Path(node_id): Path<String>) -> Html<String> {
    let template = include_str!("../../static/dashboard/metrics.html");
    Html(fill_template(template, ":node_id", &node_id))
}

/// Application detail page handler.
pub(super) async fn application_page(Path(name): Path<String>) -> Html<String> {
    let template = include_str!("../../static/dashboard/application.html");
    Html(fill_template(template, ":application_id", &name))
}

/// Tenant detail page handler.
pub(super) async fn tenant_page(Path(tenant_id): Path<String>) -> Html<String> {
    let template = include_str!("../../static/dashboard/tenant.html");
    Html(fill_template(template, ":tenant_id", &tenant_id))
}

/// Users and tenants management page.
pub(super) async fn users_page() -> Html<&'static str> {
    Html(include_str!("../../static/dashboard/users.html"))
}

/// API tokens management page.
pub(super) async fn tokens_page() -> Html<&'static str> {
    Html(include_str!("../../static/dashboard/tokens.html"))
}

/// Serve CSS file
pub(super) async fn serve_css() -> ([(header::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "text/css")],
        include_str!("../../static/dashboard.css"),
    )
}

/// Serve shared layout JavaScript file
pub(super) async fn serve_layout_js() -> ([(header::HeaderName, &'static str); 1], &'static str) {
    (
        [(header::CONTENT_TYPE, "application/javascript")],
        include_str!("../../static/dashboard/layout.js"),
    )
}

/// The response headers of every dashboard route: no content sniffing, no referrer, and no
/// framing, base-URI change or plugin content (docs/security.md, "Dashboard pages"). The
/// script-source policy is a separate step, since the pages carry inline scripts.
pub(super) async fn security_headers(mut response: Response) -> Response {
    plexspaces_common::response_headers::insert_hardening_headers(
        response.headers_mut(),
        plexspaces_common::response_headers::DASHBOARD_PAGE_POLICY,
    );
    response
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::body::Body;
    use axum::http::Request;
    use tower::ServiceExt;

    /// The layer wraps every dashboard route, so a route that sets its own stricter policy (the
    /// blob download's `sandbox`) must keep it.
    #[tokio::test]
    async fn the_layer_keeps_the_policy_a_route_set() {
        let app: axum::Router = axum::Router::new()
            .route(
                "/download",
                axum::routing::get(|| async {
                    let mut response = axum::response::Response::new(Body::from("bytes"));
                    plexspaces_common::response_headers::insert_hardening_headers(
                        response.headers_mut(),
                        plexspaces_common::response_headers::DOWNLOAD_POLICY,
                    );
                    response
                }),
            )
            .layer(axum::middleware::map_response(security_headers));
        let request = Request::builder()
            .uri("/download")
            .body(Body::empty())
            .unwrap();

        let response = app.oneshot(request).await.unwrap();

        assert_eq!(response.headers()["content-security-policy"], "sandbox");
        assert_eq!(
            response
                .headers()
                .get_all("content-security-policy")
                .iter()
                .count(),
            1
        );
    }

    /// Ends a script element, then runs a script; with a quote first, it also leaves a string.
    const PAYLOADS: [&str; 3] = [
        "</script><script>alert(1)</script>",
        "';alert(1);//",
        "\"><img src=x onerror=alert(1)>",
    ];

    /// What a page must not contain whatever the id: the payload as given, or a script of its
    /// own.
    fn assert_inert(html: &str, payload: &str, page: &str) {
        assert!(
            !html.contains(payload),
            "{page}: {payload} reached the page as it came"
        );
        assert!(
            !html.contains("<script>alert"),
            "{page}: {payload} opened a script"
        );
        assert!(
            !html.contains("<img src=x"),
            "{page}: {payload} opened an element"
        );
        assert!(
            !html.contains("';alert(1)"),
            "{page}: {payload} left a string"
        );
    }

    #[tokio::test]
    async fn no_page_inserts_its_path_parameter_unescaped() {
        for payload in PAYLOADS {
            let id = || Path(payload.to_string());
            let pages = [
                ("node", node_page(id()).await.0),
                ("metrics", metrics_page(id()).await.0),
                ("application", application_page(id()).await.0),
                ("tenant", tenant_page(id()).await.0),
            ];
            for (page, html) in &pages {
                assert_inert(html, payload, page);
            }
        }
    }

    /// Every placeholder of a template is element text (`>:x<`) or a whole single-quoted script
    /// string (`':x'`), the two places `fill_template` escapes for; anywhere else (an attribute,
    /// a double-quoted string, a template literal) the escape would not fit.
    #[test]
    fn every_placeholder_of_every_template_sits_where_the_escape_fits() {
        let dir = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("static/dashboard");
        let mut checked = 0;
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().is_none_or(|ext| ext != "html") {
                continue;
            }
            let html = std::fs::read_to_string(&path).unwrap();
            for placeholder in [":node_id", ":application_id", ":tenant_id"] {
                for (at, _) in html.match_indices(placeholder) {
                    let before = html[..at].chars().next_back();
                    let after = html[at + placeholder.len()..].chars().next();
                    let text = before == Some('>') && after == Some('<');
                    let string = before == Some('\'') && after == Some('\'');
                    assert!(
                        text || string,
                        "{}: {placeholder} at byte {at}",
                        path.display()
                    );
                    checked += 1;
                }
            }
        }
        assert!(
            checked > 0,
            "no placeholder found: the templates were not read"
        );
    }

    #[test]
    fn a_value_in_a_script_string_is_a_js_escape_and_one_in_text_an_html_escape() {
        let template = "<div>:node_id</div><script>const nodeId = ':node_id';</script>";

        let filled = fill_template(template, ":node_id", "a'b<c>");

        assert_eq!(
            filled,
            "<div>a&#39;b&lt;c&gt;</div><script>const nodeId = \
             'a\\u{27}b\\u{3c}c\\u{3e}';</script>"
        );
    }

    #[test]
    fn an_ordinary_id_is_shown_as_it_is() {
        let filled = fill_template("<b>:node_id</b>':node_id'", ":node_id", "node-1.eu_west");

        assert_eq!(filled, "<b>node-1.eu_west</b>'node-1.eu_west'");
    }

    #[test]
    fn a_value_naming_the_placeholder_is_not_substituted_again() {
        let filled = fill_template("':node_id' :node_id", ":node_id", ":node_id");

        assert_eq!(filled, "'\\u{3a}node_id' :node_id");
    }
}
