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

//! HTTP REST bridge routes for actor ask/tell operations.
//!
//! Each handler is a thin delegate to `ActorServiceImpl` via
//! `crate::http_gateway::actor_http_request`. No logic lives here.

use std::collections::HashMap;
use std::sync::Arc;

use axum::{
    extract::{rejection::BytesRejection, Path, Query, State},
    http::StatusCode,
    response::Json,
    routing::{get, MethodRouter},
    Router,
};
use serde_json::Value;

use plexspaces_services::actor_service::ActorServiceImpl;

use crate::http_gateway::effective_tenant_id_from_jwt_or_headers as effective_tenant_id;
use crate::http_gateway::ActorTarget;
use crate::http_jwt::JwtClaims;
use crate::http_routes::policy_gate;

/// Largest request body of an actor tell or ask: set here so the limit is a choice of this
/// router and not axum's default of the day.
const ACTOR_BODY_LIMIT_BYTES: usize = 2 * 1024 * 1024;

/// State shared across actor HTTP bridge handlers.
#[derive(Clone)]
pub struct ActorRouteState {
    /// Actor service that handles ask/tell dispatch.
    pub actor_service: Arc<ActorServiceImpl>,
    /// True when auth is disabled (e.g. local testing).
    pub auth_disabled: bool,
    /// JWT key pair for validating bearer tokens when auth is enabled.
    pub jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
}

/// One argument per extractor plus the verb and path suffix the route fixes, so the arity
/// is what the call sites need.
#[allow(clippy::too_many_arguments)]
async fn handle_ask(
    s: ActorRouteState,
    jwt: Option<axum::extract::Extension<JwtClaims>>,
    Path((namespace, actor_type)): Path<(String, String)>,
    query: Query<HashMap<String, String>>,
    headers: axum::http::HeaderMap,
    method: axum::http::Method,
    subpath: &str,
    body: Option<Result<axum::body::Bytes, BytesRejection>>,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let tenant_id =
        effective_tenant_id(&jwt, s.auth_disabled, s.jwt_key_pair.as_deref(), &headers)?;
    let target = ActorTarget::from_segments(namespace, actor_type, subpath == "ask")?;
    // Judged after authentication so a caller who may not post learns nothing about the body.
    let body = body.transpose().map_err(unreadable_body)?;
    crate::http_gateway::actor_http_request(
        tenant_id,
        method,
        target,
        Some(query),
        body,
        headers,
        !s.auth_disabled,
        s.actor_service,
    )
    .await
}

/// Build the actor HTTP bridge router.
pub fn actor_router(
    actor_service: Arc<ActorServiceImpl>,
    auth_disabled: bool,
    jwt_key_pair: Option<Arc<plexspaces_grpc_middleware::JwtKeyPair>>,
) -> Router {
    let state = ActorRouteState {
        actor_service,
        auth_disabled,
        jwt_key_pair,
    };

    Router::new()
        // Base actor routes: GET=ask, POST/PUT=tell, DELETE=stop
        .route(policy_gate::ACTORS.path, ask_routes("").delete(handle_stop))
        // Explicit /ask sub-routes: GET/POST/PUT
        .route(policy_gate::ACTORS_ASK.path, ask_routes("ask"))
        .layer(axum::extract::DefaultBodyLimit::max(ACTOR_BODY_LIMIT_BYTES))
        .with_state(state)
}

/// GET, POST and PUT handlers that forward to `handle_ask` for the path ending in `subpath`.
fn ask_routes(subpath: &'static str) -> MethodRouter<ActorRouteState> {
    use axum::http::Method;

    // The body arrives as a `Result` so the refusal happens after authentication (see
    // `handle_ask`), not in the extractor.
    get(
        move |State(s): State<ActorRouteState>,
              jwt: Option<axum::extract::Extension<JwtClaims>>,
              target: Path<(String, String)>,
              query: Query<HashMap<String, String>>,
              headers: axum::http::HeaderMap| {
            handle_ask(s, jwt, target, query, headers, Method::GET, subpath, None)
        },
    )
    .post(
        move |State(s): State<ActorRouteState>,
              jwt: Option<axum::extract::Extension<JwtClaims>>,
              target: Path<(String, String)>,
              query: Query<HashMap<String, String>>,
              headers: axum::http::HeaderMap,
              body: Result<axum::body::Bytes, BytesRejection>| {
            handle_ask(
                s,
                jwt,
                target,
                query,
                headers,
                Method::POST,
                subpath,
                Some(body),
            )
        },
    )
    .put(
        move |State(s): State<ActorRouteState>,
              jwt: Option<axum::extract::Extension<JwtClaims>>,
              target: Path<(String, String)>,
              query: Query<HashMap<String, String>>,
              headers: axum::http::HeaderMap,
              body: Result<axum::body::Bytes, BytesRejection>| {
            handle_ask(
                s,
                jwt,
                target,
                query,
                headers,
                Method::PUT,
                subpath,
                Some(body),
            )
        },
    )
}

/// A body that cannot be read must not reach the actor as an empty message. The text is fixed:
/// the extractor's own text names internals of the transport.
fn unreadable_body(rejection: BytesRejection) -> (StatusCode, Json<Value>) {
    let (status, message) = match rejection.status() {
        StatusCode::PAYLOAD_TOO_LARGE => (
            StatusCode::PAYLOAD_TOO_LARGE,
            "the request body exceeds the size limit",
        ),
        _ => (
            StatusCode::BAD_REQUEST,
            "the request body could not be read",
        ),
    };
    (
        status,
        Json(serde_json::json!({ "code": status.as_u16(), "message": message })),
    )
}

async fn handle_stop(
    State(s): State<ActorRouteState>,
    jwt: Option<axum::extract::Extension<JwtClaims>>,
    Path((namespace, actor_type)): Path<(String, String)>,
    headers: axum::http::HeaderMap,
) -> Result<Json<Value>, (StatusCode, Json<Value>)> {
    let tenant_id =
        effective_tenant_id(&jwt, s.auth_disabled, s.jwt_key_pair.as_deref(), &headers)?;
    let target = ActorTarget::from_segments(namespace, actor_type, false)?;
    crate::http_gateway::stop_actor_http_request(
        tenant_id,
        target.namespace,
        target.actor_type,
        &headers,
        !s.auth_disabled,
        s.actor_service,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::http_gateway::test_support::{bearer, gateway_state, request, status_of, test_key};

    const ASK: &str = "/api/v1/actors/ns/counter";

    #[tokio::test]
    async fn a_valid_bearer_without_verified_claims_is_unauthorized_on_every_actor_verb() {
        let key = test_key();
        let state = gateway_state(Some(key.clone()), Ok(false));
        let router = actor_router(state.0.clone(), false, Some(key.clone()));
        let token = bearer(&key, true);
        for method in ["GET", "POST", "PUT", "DELETE"] {
            let req = request(method, ASK, Some(&token), None);
            assert_eq!(
                status_of(router.clone(), req).await,
                StatusCode::UNAUTHORIZED,
                "{method}"
            );
        }
    }

    /// The status of `method uri` for a caller holding `namespaces`, through the real HTTP auth
    /// middleware and the actor router. Only refusals are asserted with this: an accepted call
    /// would reach an actor service that has no registry here.
    async fn status_for(method: &str, uri: &str, namespaces: &[&str]) -> StatusCode {
        use crate::http_gateway::test_support::{behind_auth, signed_api_token_for};
        let key = test_key();
        let state = gateway_state(Some(key.clone()), Ok(false));
        let router = behind_auth(
            actor_router(state.0.clone(), false, Some(key.clone())),
            state,
        );
        let token = format!(
            "Bearer {}",
            signed_api_token_for(&key, "tenant-a", false, namespaces)
        );
        status_of(router, request(method, uri, Some(&token), None)).await
    }

    const VERBS: [&str; 4] = ["GET", "POST", "PUT", "DELETE"];

    #[tokio::test]
    async fn a_canonical_id_smuggled_in_the_type_segment_is_refused_on_every_verb() {
        // Tier 1 sees the raw path (namespace `a`, allowed); the router decodes `%2F%2F` into
        // `//`, which the actor service would take for a canonical id of namespace `b`.
        for uri in ["/api/v1/actors/a/x%2F%2Ft::b@n1", "/api/v1/actors/a/x%2Fy"] {
            for method in VERBS {
                assert_eq!(
                    status_for(method, uri, &["a"]).await,
                    StatusCode::BAD_REQUEST,
                    "{method} {uri}"
                );
            }
        }
        // The explicit `/ask` route serves GET, POST and PUT.
        for uri in [
            "/api/v1/actors/a/x%2F%2Ft::b@n1/ask",
            "/api/v1/actors/a/x%2Fy/ask",
        ] {
            for method in ["GET", "POST", "PUT"] {
                assert_eq!(
                    status_for(method, uri, &["a"]).await,
                    StatusCode::BAD_REQUEST,
                    "{method} {uri}"
                );
            }
        }
    }

    #[tokio::test]
    async fn a_decoded_slash_in_the_namespace_segment_is_refused() {
        // Tier 1 reads the raw segment `x%2Fy` (not an allowed name); a wildcard holder gets
        // past it and meets the edge check.
        assert_eq!(
            status_for("GET", "/api/v1/actors/x%2Fy/counter", &["a"]).await,
            StatusCode::FORBIDDEN
        );
        assert_eq!(
            status_for("GET", "/api/v1/actors/x%2Fy/counter", &["*"]).await,
            StatusCode::BAD_REQUEST
        );
    }

    #[tokio::test]
    async fn a_path_namespace_the_token_does_not_reach_is_forbidden_on_every_verb() {
        for method in VERBS {
            for uri in ["/api/v1/actors/b/counter", "/api/v1/actors/b/counter/ask"] {
                assert_eq!(
                    status_for(method, uri, &["a"]).await,
                    StatusCode::FORBIDDEN,
                    "{method} {uri}"
                );
                assert_eq!(
                    status_for(method, uri, &[]).await,
                    StatusCode::FORBIDDEN,
                    "{method} {uri} no claim"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_actor_type_named_ask_in_a_foreign_namespace_is_forbidden_on_every_verb() {
        // `/b/ask` does not parse as a target (one segment plus the suffix) yet the router
        // serves it as namespace `b`, type `ask`: tier 1 must still judge namespace `b`.
        for method in VERBS {
            for uri in ["/api/v1/actors/b/ask", "/api/v1/actors/b/ask/ask"] {
                assert_eq!(
                    status_for(method, uri, &["a"]).await,
                    StatusCode::FORBIDDEN,
                    "{method} {uri}"
                );
            }
        }
    }

    #[tokio::test]
    async fn an_empty_path_namespace_is_refused_by_the_services_for_a_restricted_token() {
        // Tier 1 lets an unnamed namespace through; ask/tell (the actor service) and stop (the
        // HTTP caller context) refuse it for a token that does not hold the wildcard.
        for method in VERBS {
            for grant in [&["a"][..], &[][..]] {
                assert_eq!(
                    status_for(method, "/api/v1/actors//counter", grant).await,
                    StatusCode::FORBIDDEN,
                    "{method} {grant:?}"
                );
            }
        }
    }

    /// The status of `method uri` with `body`, through the HTTP auth middleware, for a caller
    /// holding the namespaces in `namespaces` (`None`: no credentials).
    async fn status_with_body(
        method: &str,
        uri: &str,
        namespaces: Option<&[&str]>,
        body: axum::body::Body,
    ) -> StatusCode {
        use crate::http_gateway::test_support::{behind_auth, signed_api_token_for};
        let key = test_key();
        let state = gateway_state(Some(key.clone()), Ok(false));
        let router = behind_auth(
            actor_router(state.0.clone(), false, Some(key.clone())),
            state,
        );
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if let Some(namespaces) = namespaces {
            let token = signed_api_token_for(&key, "tenant-a", false, namespaces);
            builder = builder.header("authorization", format!("Bearer {token}"));
        }
        status_of(router, builder.body(body).unwrap()).await
    }

    /// Both routes that carry a body: tell on the actor path and ask on `/ask`.
    const BODY_URIS: [&str; 2] = ["/api/v1/actors/a/counter", "/api/v1/actors/a/counter/ask"];

    #[tokio::test]
    async fn a_body_that_fails_to_read_is_a_bad_request_not_an_empty_message() {
        for method in ["POST", "PUT"] {
            for uri in BODY_URIS {
                let broken = futures::stream::once(async {
                    Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other("reset"))
                });
                let status = status_with_body(
                    method,
                    uri,
                    Some(&["a"]),
                    axum::body::Body::from_stream(broken),
                )
                .await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn a_body_over_the_size_limit_is_payload_too_large() {
        for method in ["POST", "PUT"] {
            for uri in BODY_URIS {
                let body = axum::body::Body::from(vec![0u8; ACTOR_BODY_LIMIT_BYTES + 1]);
                let status = status_with_body(method, uri, Some(&["a"]), body).await;
                assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{method} {uri}");
            }
        }
    }

    fn oversized() -> axum::body::Body {
        axum::body::Body::from(vec![0u8; ACTOR_BODY_LIMIT_BYTES + 1])
    }

    fn broken() -> axum::body::Body {
        let failing = futures::stream::once(async {
            Err::<axum::body::Bytes, std::io::Error>(std::io::Error::other("reset"))
        });
        axum::body::Body::from_stream(failing)
    }

    /// The status of `method uri` with `body` straight from the actor router: no auth
    /// middleware, so only the handler's own order of checks decides.
    async fn status_from_handler(
        auth_disabled: bool,
        method: &str,
        uri: &str,
        authorization: Option<&str>,
        body: axum::body::Body,
    ) -> StatusCode {
        let key = test_key();
        let state = gateway_state(Some(key.clone()), Ok(false));
        let router = actor_router(state.0.clone(), auth_disabled, Some(key));
        let mut builder = axum::http::Request::builder().method(method).uri(uri);
        if let Some(value) = authorization {
            builder = builder.header("authorization", value);
        }
        status_of(router, builder.body(body).unwrap()).await
    }

    #[tokio::test]
    async fn the_handler_authenticates_before_it_judges_the_body() {
        // A valid bearer is not verified claims: only the middleware turns one into the other.
        let token = bearer(&test_key(), true);
        for method in ["POST", "PUT"] {
            for uri in BODY_URIS {
                for body in [oversized, broken] {
                    let status =
                        status_from_handler(false, method, uri, Some(&token), body()).await;
                    assert_eq!(status, StatusCode::UNAUTHORIZED, "{method} {uri}");
                }
            }
        }
    }

    #[tokio::test]
    async fn the_handler_reports_a_bad_target_before_it_judges_the_body() {
        // Authentication is off here, so the target is the first thing the handler can refuse.
        for method in ["POST", "PUT"] {
            for uri in ["/api/v1/actors/a/x%2Fy", "/api/v1/actors/a/x%2Fy/ask"] {
                for body in [oversized, broken] {
                    let status = status_from_handler(true, method, uri, None, body()).await;
                    assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}");
                }
            }
        }
        // The size is the only difference between the two refusals of a good target.
        let status = status_from_handler(true, "POST", BODY_URIS[0], None, oversized()).await;
        assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE);
    }

    #[tokio::test]
    async fn a_broken_body_is_a_bad_request_with_authentication_off_too() {
        for method in ["POST", "PUT"] {
            for uri in BODY_URIS {
                let status = status_from_handler(true, method, uri, None, broken()).await;
                assert_eq!(status, StatusCode::BAD_REQUEST, "{method} {uri}");
            }
        }
    }

    #[tokio::test]
    async fn authentication_comes_before_the_body_is_judged() {
        // Without credentials, or for a namespace the token does not reach, a bad body must not
        // change the refusal: nothing about the body is revealed to a caller who may not post.
        for uri in BODY_URIS {
            let oversized = || axum::body::Body::from(vec![0u8; 3 * 1024 * 1024]);
            assert_eq!(
                status_with_body("POST", uri, None, oversized()).await,
                StatusCode::UNAUTHORIZED,
                "{uri} no credentials"
            );
            assert_eq!(
                status_with_body("POST", uri, Some(&["b"]), oversized()).await,
                StatusCode::FORBIDDEN,
                "{uri} other namespace"
            );
        }
    }

    #[tokio::test]
    async fn authentication_on_without_a_key_is_unavailable() {
        let state = gateway_state(None, Ok(false));
        let router = actor_router(state.0.clone(), false, None);
        let status = status_of(router, request("GET", ASK, None, None)).await;
        assert_eq!(status, StatusCode::SERVICE_UNAVAILABLE);
    }
}
