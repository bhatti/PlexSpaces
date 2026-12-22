// SPDX-License-Identifier: AGPL-3.0-or-later
// Copyright (C) 2025 Shahzad A. Bhatti <bhatti@plexobject.com>
//
// This file is part of PlexSpaces.

//! A Rust service with its own HTTP API and its own database that embeds a PlexSpaces node.
//!
//! The node is a library here: no gRPC listener, no config files, its own SQLite file next to
//! the application's. Requests reach an actor through `ask`; the application stores the result
//! in its own database.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Path, State};
use axum::routing::{get, post};
use axum::{Json, Router};
use plexspaces_actor::{RequestContext, RequestContextExt};
use plexspaces_node::NodeBuilder;
use plexspaces_proto::common::v1::BackpressureStrategy;
use plexspaces_proto::mailbox::v1::MailboxConfig;
use plexspaces_sdk::{
    call_message, gen_server_actor, json, plexspaces_handlers, spawn_with_options, ActorRef,
    ActorContext, BehaviorError, Message, SpawnOptions, Value,
};
use sqlx::SqlitePool;

const TENANT: &str = "demo-tenant";
const NAMESPACE: &str = "demo";

/// Counts increments. State lives in the actor; the application's database keeps the history.
#[gen_server_actor]
struct Counter {
    count: i64,
}

#[plexspaces_handlers]
impl Counter {
    #[handler("increment")]
    async fn increment(
        &mut self,
        _ctx: &ActorContext,
        _msg: &Message,
    ) -> Result<Value, BehaviorError> {
        self.count += 1;
        Ok(json!({ "count": self.count }))
    }
}

/// What the HTTP handlers share: the application's database and a handle on the actor.
#[derive(Clone)]
struct AppState {
    db: SqlitePool,
    counter: ActorRef,
    ctx: Arc<RequestContext>,
}

async fn increment(
    State(app): State<AppState>,
    Path(name): Path<String>,
) -> Result<Json<Value>, String> {
    let reply = app
        .counter
        .ask(
            &app.ctx,
            call_message(json!({ "action": "increment" })),
            Duration::from_secs(5),
        )
        .await
        .map_err(|e| e.to_string())?;
    let body: Value = serde_json::from_slice(&reply.payload).map_err(|e| e.to_string())?;
    let count = body["count"].as_i64().ok_or("reply without a count")?;
    sqlx::query("INSERT INTO increments (name, count) VALUES (?, ?)")
        .bind(&name)
        .bind(count)
        .execute(&app.db)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Json(json!({ "name": name, "count": count })))
}

async fn history(State(app): State<AppState>) -> Result<Json<Value>, String> {
    let rows: Vec<(String, i64)> = sqlx::query_as("SELECT name, count FROM increments ORDER BY id")
        .fetch_all(&app.db)
        .await
        .map_err(|e| e.to_string())?;
    Ok(Json(json!({ "increments": rows })))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let data = tempfile::tempdir()?;

    // The application's own database, with its own schema and migrations.
    let app_db = SqlitePool::connect(&format!(
        "sqlite://{}?mode=rwc",
        data.path().join("app.db").display()
    ))
    .await?;
    sqlx::query("CREATE TABLE increments (id INTEGER PRIMARY KEY, name TEXT NOT NULL, count INTEGER NOT NULL)")
        .execute(&app_db)
        .await?;

    // The node gets a database of its own; `try_build` returns an error instead of exiting the
    // process, and starts no network listener.
    let node = NodeBuilder::new("embedded-node")
        .with_embedded_db(data.path().join("plexspaces.db").display().to_string())
        .try_build()
        .await?;

    let ctx = Arc::new(RequestContext::new_without_auth(
        TENANT.to_string(),
        NAMESPACE.to_string(),
    ));
    let counter = spawn_with_options(
        &ctx,
        node.service_locator(),
        "counter",
        NAMESPACE,
        Counter { count: 0 },
        SpawnOptions::new().with_mailbox(MailboxConfig {
            capacity: 256,
            backpressure_strategy: BackpressureStrategy::BackpressureStrategyError as i32,
            ..Default::default()
        }),
    )
    .await
    .map_err(|e| e.to_string())?;
    println!("Actor spawned: {}", counter.id());

    let app = Router::new()
        .route("/increment/{name}", post(increment))
        .route("/history", get(history))
        .with_state(AppState {
            db: app_db,
            counter,
            ctx,
        });
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await?;
    let base = format!("http://{}", listener.local_addr()?);
    tokio::spawn(async move { axum::serve(listener, app).await });
    println!("Application API listening on {base}");

    let http = reqwest::Client::new();
    for expected in 1..=3 {
        let reply: Value = http
            .post(format!("{base}/increment/clicks"))
            .send()
            .await?
            .error_for_status()?
            .json()
            .await?;
        assert_eq!(reply["count"], expected, "the actor counts in order");
    }
    let history: Value = http
        .get(format!("{base}/history"))
        .send()
        .await?
        .error_for_status()?
        .json()
        .await?;
    assert_eq!(history["increments"].as_array().map(Vec::len), Some(3));
    println!("History from the application's database: {history}");

    println!("Embed example completed");
    Ok(())
}
