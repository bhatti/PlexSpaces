// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>

//! `plexspaces token create|list|revoke`: API tokens of a running node.
//!
//! ## Design
//! The operator holds the node's signing key file, which is already full trust (it can sign any
//! JWT). The commands sign a five-minute admin JWT from it and call the node's normal token
//! routes, so every rule of minting (role and namespace caps, lifetime limit, revocation row) is
//! the node's own and there is one code path. The user is found by email, so the account must
//! exist: a node creates its first admin from `security.bootstrap_admin`.
//! Rejected: writing the database directly (needs DB access, duplicates the rules).

use anyhow::{bail, Context, Result};
use clap::{Args, Subcommand};
use serde_json::{json, Value};

use crate::node_channel::{http_client_for_token, NodeHttp};

/// Name the signing identity carries; it is no account, only the operator holding the key.
const CLI_SUBJECT: &str = "plexspaces-cli";
/// Lifetime of the admin JWT the commands sign for themselves.
const ADMIN_JWT_SECS: i64 = 300;
const USERS_PATH: &str = "/api/v1/auth/users";
const TOKENS_PATH: &str = "/api/v1/auth/tokens";

/// Which node to call and as whom.
#[derive(Debug, Args)]
pub struct NodeAuth {
    /// Node address (host:port, or an http:// / https:// URL; https needs PLEXSPACES_TLS_CA)
    #[arg(long, default_value = "localhost:8000")]
    node: String,
    /// Path to the node's ES256 private key PEM (default: PLEXSPACES_JWT_PRIVATE_KEY_FILE)
    #[arg(long, env = plexspaces_common::config_manager::ENV_JWT_PRIVATE_KEY_FILE)]
    private_key_file: Option<String>,
    /// Tenant of the user
    #[arg(long)]
    tenant_id: String,
}

/// Subcommands of `plexspaces token`.
#[derive(Debug, Subcommand)]
pub enum TokenCommand {
    /// Mint an API token for a user; prints the token alone on stdout, once
    Create {
        #[command(flatten)]
        auth: NodeAuth,
        /// Email of the user the token belongs to
        #[arg(long)]
        user: String,
        /// Name shown in `token list`
        #[arg(long)]
        name: String,
        /// Comma-separated roles the token carries (e.g. operator); `admin` needs an admin user
        #[arg(long, value_delimiter = ',')]
        roles: Vec<String>,
        /// Comma-separated namespaces the token may reach, or "*" for all of the tenant's
        #[arg(long, value_delimiter = ',')]
        namespaces: Vec<String>,
        /// Lifetime such as 30d, 12h, 90m or 600s (default: the node's default, 90 days)
        #[arg(long, value_parser = parse_ttl_secs)]
        ttl: Option<i64>,
    },
    /// List the tokens of a user
    List {
        #[command(flatten)]
        auth: NodeAuth,
        /// Email of the user whose tokens to list
        #[arg(long)]
        user: String,
    },
    /// Revoke a token; calls with it are refused from then on
    Revoke {
        #[command(flatten)]
        auth: NodeAuth,
        /// Token id from `token create` or `token list`
        token_id: String,
    },
}

/// Runs one `token` subcommand.
pub async fn handle(command: TokenCommand) -> Result<()> {
    match command {
        TokenCommand::Create {
            auth,
            user,
            name,
            roles,
            namespaces,
            ttl,
        } => {
            let api = Api::connect(&auth)?;
            let user_id = api.resolve_user(&auth.tenant_id, &user).await?;
            let created = api
                .create(&user_id, &name, &roles, &namespaces, ttl)
                .await?;
            // The token is shown once and is not stored; stdout carries nothing else.
            println!("{}", created["token"].as_str().context("the node returned no token")?);
            eprintln!(
                "token_id: {}  roles: {}  expires_at: {}",
                created["token_id"].as_str().unwrap_or_default(),
                roles.join(","),
                created["expires_at"]
            );
            if namespaces.is_empty() {
                eprintln!("Hint: the token carries no namespaces, so it reaches none. Pass --namespaces a,b (or \"*\").");
            }
            Ok(())
        }
        TokenCommand::List { auth, user } => {
            let api = Api::connect(&auth)?;
            let user_id = api.resolve_user(&auth.tenant_id, &user).await?;
            for token in api.list(&user_id).await? {
                println!(
                    "{}\t{}\troles={}\texpires_at={}",
                    token["token_id"].as_str().unwrap_or_default(),
                    token["name"].as_str().unwrap_or_default(),
                    token["roles"],
                    token["expires_at"]
                );
            }
            Ok(())
        }
        TokenCommand::Revoke { auth, token_id } => {
            Api::connect(&auth)?.revoke(&token_id).await?;
            eprintln!("revoked {token_id}");
            Ok(())
        }
    }
}

/// The node's token routes, called with a self-signed admin JWT.
struct Api {
    http: NodeHttp,
}

impl Api {
    fn connect(auth: &NodeAuth) -> Result<Self> {
        let key = plexspaces_cli::security::load_signing_key(auth.private_key_file.clone())?;
        let jwt = plexspaces_grpc_middleware::sign_jwt_with_keypair(
            &key,
            &admin_claims(&auth.tenant_id, chrono::Utc::now())?,
        )
        .map_err(|e| anyhow::anyhow!(e))?;
        Ok(Self {
            http: http_client_for_token(&auth.node, &jwt)?,
        })
    }

    fn url(&self, path: &str) -> String {
        format!("{}{path}", self.http.base_url)
    }

    async fn resolve_user(&self, tenant_id: &str, email: &str) -> Result<String> {
        let found = self
            .send(self.http.client.get(self.url(USERS_PATH)).query(&[("email", email)]))
            .await?;
        found["users"]
            .as_array()
            .and_then(|users| users.first())
            .and_then(|user| user["user_id"].as_str())
            .map(str::to_string)
            .with_context(|| {
                format!(
                    "no user {} in tenant {}; a node creates its first admin from security.bootstrap_admin",
                    email, tenant_id
                )
            })
    }

    async fn create(
        &self,
        user_id: &str,
        name: &str,
        roles: &[String],
        namespaces: &[String],
        ttl: Option<i64>,
    ) -> Result<Value> {
        let mut body = json!({"name": name, "user_id": user_id, "roles": roles, "namespaces": namespaces});
        if let Some(ttl) = ttl {
            body["ttl_seconds"] = json!(ttl);
        }
        self.send(self.http.client.post(self.url(TOKENS_PATH)).json(&body)).await
    }

    /// Every token of the user: follows the node's pages so a long list is never cut short.
    async fn list(&self, user_id: &str) -> Result<Vec<Value>> {
        let mut tokens = Vec::new();
        loop {
            let page = self
                .send(self.http.client.get(self.url(TOKENS_PATH)).query(&[
                    ("user_id", user_id),
                    ("offset", &tokens.len().to_string()),
                ]))
                .await?;
            let batch = page["tokens"].as_array().cloned().unwrap_or_default();
            let empty = batch.is_empty();
            tokens.extend(batch);
            if empty || page["page"]["has_next"] != true {
                return Ok(tokens);
            }
        }
    }

    async fn revoke(&self, token_id: &str) -> Result<()> {
        // Ids are ULIDs; anything else would change the route when put in the path.
        if token_id.is_empty() || !token_id.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_') {
            bail!("'{token_id}' is not a token id");
        }
        self.send(self.http.client.delete(self.url(&format!("{TOKENS_PATH}/{token_id}"))))
            .await
            .map(drop)
    }

    /// Sends the request; a refusal carries the node's own message.
    async fn send(&self, request: reqwest::RequestBuilder) -> Result<Value> {
        let response = request.send().await.context("could not reach the node")?;
        let status = response.status();
        let body: Value = response.json().await.unwrap_or(Value::Null);
        if !status.is_success() {
            let message = body["message"].as_str().unwrap_or("no message");
            bail!("the node answered {status}: {message}");
        }
        Ok(body)
    }
}

/// Claims of the short admin JWT the commands send: the tenant's admin, all its namespaces.
fn admin_claims(
    tenant_id: &str,
    now: chrono::DateTime<chrono::Utc>,
) -> Result<plexspaces_grpc_middleware::JwtClaims> {
    plexspaces_common::validate_tenant_name(tenant_id, true).context("Invalid --tenant-id")?;
    Ok(plexspaces_grpc_middleware::JwtClaims {
        sub: CLI_SUBJECT.to_string(),
        exp: now.timestamp() + ADMIN_JWT_SECS,
        iat: now.timestamp(),
        tenant_id: tenant_id.to_string(),
        is_admin: true,
        roles: vec![plexspaces_services::user_service::token_request::ADMIN_ROLE.to_string()],
        namespaces: vec!["*".to_string()],
        ..Default::default()
    })
}

/// Seconds in `30d`, `12h`, `90m` or `600s`.
fn parse_ttl_secs(text: &str) -> Result<i64, String> {
    let unit = text.chars().last().ok_or("empty lifetime")?;
    let per_unit = match unit {
        'd' => 86_400,
        'h' => 3_600,
        'm' => 60,
        's' => 1,
        _ => return Err(format!("'{text}': end the lifetime with d, h, m or s (for example 30d)")),
    };
    text[..text.len() - 1]
        .parse::<i64>()
        .ok()
        .filter(|n| *n > 0)
        .and_then(|n| n.checked_mul(per_unit))
        .ok_or_else(|| format!("'{text}': not a positive lifetime such as 30d"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::extract::{Path, Query};
    use axum::routing::{delete, get};
    use axum::{http::StatusCode, Json, Router};
    use std::collections::HashMap;

    #[test]
    fn lifetimes_parse_with_a_unit_and_refuse_anything_else() {
        assert_eq!(parse_ttl_secs("30d"), Ok(30 * 86_400));
        assert_eq!(parse_ttl_secs("12h"), Ok(43_200));
        assert_eq!(parse_ttl_secs("90m"), Ok(5_400));
        assert_eq!(parse_ttl_secs("600s"), Ok(600));
        for bad in ["", "30", "d", "0d", "-1d", "1.5h", "99999999999999999999d"] {
            assert!(parse_ttl_secs(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_admin_jwt_is_short_lived_admin_of_the_tenant_and_refuses_a_reserved_tenant() {
        let now = chrono::Utc::now();
        let claims = admin_claims("acme", now).unwrap();
        assert!(claims.is_admin && claims.roles == ["admin"] && claims.namespaces == ["*"]);
        assert_eq!(claims.exp - claims.iat, ADMIN_JWT_SECS);
        assert!(admin_claims("default", now).is_err());
    }

    /// A node stand-in: one user, tokens listed per `user_id`, create echoing a token, revoke
    /// refusing unknown ids with the node's message. Requires the admin bearer on every call.
    async fn stub() -> NodeHttp {
        let app = Router::new()
            .route(
                USERS_PATH,
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    let users = if q.get("email").map(String::as_str) == Some("ops@example.com") {
                        json!([{"user_id": "u1"}])
                    } else {
                        json!([])
                    };
                    Json(json!({ "users": users }))
                })
                .layer(axum::middleware::from_fn(require_bearer)),
            )
            .route(
                TOKENS_PATH,
                get(|Query(q): Query<HashMap<String, String>>| async move {
                    assert_eq!(q["user_id"], "u1");
                    // Two pages of one token each.
                    let (id, more) = if q["offset"] == "0" { ("t1", true) } else { ("t2", false) };
                    Json(json!({"tokens": [{"token_id": id, "name": "ci"}], "page": {"has_next": more}}))
                })
                .post(|Json(body): Json<Value>| async move {
                    assert_eq!(body["user_id"], "u1");
                    assert_eq!(body["ttl_seconds"], 2_592_000);
                    Json(json!({"token": "jwt-value", "token_id": "t9", "expires_at": 1}))
                })
                .layer(axum::middleware::from_fn(require_bearer)),
            )
            .route(
                "/api/v1/auth/tokens/{id}",
                delete(|Path(id): Path<String>| async move {
                    if id == "t1" {
                        (StatusCode::OK, Json(json!({"ok": true})))
                    } else {
                        (StatusCode::NOT_FOUND, Json(json!({"code": 404, "message": "token not found"})))
                    }
                })
                .layer(axum::middleware::from_fn(require_bearer)),
            );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
        http_client_for_token(&address.to_string(), "admin-jwt").unwrap()
    }

    async fn require_bearer(
        request: axum::extract::Request,
        next: axum::middleware::Next,
    ) -> axum::response::Response {
        use axum::response::IntoResponse;
        match request.headers().get("authorization").and_then(|v| v.to_str().ok()) {
            Some("Bearer admin-jwt") => next.run(request).await,
            _ => StatusCode::UNAUTHORIZED.into_response(),
        }
    }

    #[tokio::test]
    async fn create_list_and_revoke_call_the_nodes_token_routes_as_the_signed_admin() {
        let api = Api { http: stub().await };
        let user_id = api.resolve_user("acme", "ops@example.com").await.unwrap();
        assert_eq!(user_id, "u1");
        let created = api
            .create(&user_id, "ci", &["operator".into()], &["*".into()], Some(2_592_000))
            .await
            .unwrap();
        assert_eq!(created["token"], "jwt-value");
        let listed = api.list(&user_id).await.unwrap();
        assert_eq!(listed.len(), 2, "both pages are read");
        assert_eq!(listed[1]["token_id"], "t2");
        api.revoke("t1").await.unwrap();
    }

    #[tokio::test]
    async fn an_unknown_user_and_a_refusal_say_why() {
        let api = Api { http: stub().await };
        let missing = api.resolve_user("acme", "nobody@example.com").await.unwrap_err();
        assert!(missing.to_string().contains("security.bootstrap_admin"), "{missing}");
        let refused = api.revoke("nope").await.unwrap_err();
        assert!(
            refused.to_string().contains("404") && refused.to_string().contains("token not found"),
            "{refused}"
        );
    }
}
