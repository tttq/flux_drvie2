//! 后台任务 API。

use crate::server::middleware::{audit, ok, ApiResult, AuthUser};
use crate::server::ServerState;
use axum::extract::{Path, Query, State};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};

#[derive(Debug, Deserialize)]
pub struct TaskQuery {
    pub status: Option<String>,
    pub limit: Option<i64>,
}

#[derive(Debug, Deserialize)]
pub struct CreateTaskInput {
    pub source: String,
    pub target: String,
    #[serde(default)]
    pub overwrite: bool,
}

pub async fn list(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<TaskQuery>,
) -> ApiResult<Value> {
    let items = state
        .tasks
        .list(query.limit.unwrap_or(100), query.status.as_deref())
        .await?;
    ok(json!({ "items": items, "stats": state.tasks.stats().await }))
}

pub async fn create(
    State(state): State<ServerState>,
    auth: AuthUser,
    Json(input): Json<CreateTaskInput>,
) -> ApiResult<Value> {
    let task = state
        .tasks
        .create_copy(&input.source, &input.target, input.overwrite)
        .await?;
    audit(
        &state,
        &auth.username,
        "task.create",
        &format!("{} -> {}", input.source, input.target),
    )
    .await;
    ok(json!(task))
}

pub async fn get_one(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    ok(json!(state.tasks.get(&id).await?))
}

pub async fn pause(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    ok(json!(state.tasks.pause(&id).await?))
}

pub async fn resume(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    ok(json!(state.tasks.resume(&id).await?))
}

pub async fn cancel(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    ok(json!(state.tasks.cancel(&id).await?))
}

pub async fn remove(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Path(id): Path<String>,
) -> ApiResult<Value> {
    state.tasks.remove(&id).await?;
    ok(json!({ "ok": true }))
}

pub async fn clear_finished(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let removed = state.tasks.clear_finished().await?;
    ok(json!({ "removed": removed }))
}
