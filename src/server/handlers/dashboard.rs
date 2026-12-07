//! 仪表盘：系统总览、带宽、事件与 SSE 推送。

use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use axum::extract::{Query, State};
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::Response;
use futures::stream::Stream;
use serde::Deserialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use std::time::Duration;

#[derive(Debug, Deserialize)]
pub struct EventQuery {
    pub since: Option<i64>,
    pub limit: Option<i64>,
}

pub async fn overview(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let records = state.storages.list();
    let quota_futures = records.iter().map(|record| {
        let record = record.clone();
        let storages = state.storages.clone();
        let ttl = state.cfg.cache.quota_ttl_secs;
        async move {
            let quota = tokio::time::timeout(
                Duration::from_secs(3),
                storages.quota_cached(&record.id, ttl),
            )
            .await
            .ok()
            .and_then(|result| result.ok());
            (record, quota)
        }
    });
    let mut storages = Vec::new();
    let mut total = 0u64;
    let mut used = 0u64;
    for (record, quota) in futures::future::join_all(quota_futures).await {
        if let Some(quota) = quota {
            total += quota.total;
            used += quota.used;
        }
        storages.push(json!({
            "id": record.id,
            "name": record.name,
            "provider": record.provider,
            "mount_path": record.mount_path,
            "enabled": record.enabled,
            "last_error": record.last_error,
            "last_sync_at": record.last_sync_at,
            "quota": quota.map(|q| json!({
                "total": q.total,
                "used": q.used,
                "free": q.free(),
                "usage": if q.total > 0 { q.used as f64 / q.total as f64 * 100.0 } else { 0.0 },
            })),
        }));
    }
    let task_stats = state.tasks.stats().await;
    let vfs_stats = state.vfs.stats().await;
    let io = state.vfs.io().snapshot();
    let (cache_hits, cache_misses, cache_entries) = state.vfs.cache().stats();
    let event_list = state.vfs.recent_events(12).await.unwrap_or_default();
    let webdav_users: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM webdav_users")
        .fetch_one(state.db.pool())
        .await
        .unwrap_or(0);
    let db_size = std::fs::metadata(state.cfg.db_path())
        .map(|meta| meta.len())
        .unwrap_or(0);
    let hostname = std::env::var("COMPUTERNAME")
        .or_else(|_| std::env::var("HOSTNAME"))
        .unwrap_or_else(|_| "flux-drive".into());

    ok(json!({
        "version": crate::VERSION,
        "hostname": hostname,
        "platform": std::env::consts::OS,
        "arch": std::env::consts::ARCH,
        "uptime": state.started_at.elapsed().as_secs(),
        "fuse_supported": crate::protocols::fuse::supported(),
        "data_dir": state.cfg.data_dir().to_string_lossy(),
        "db_size": db_size,
        "disk": {
            "total": total,
            "used": used,
            "free": total.saturating_sub(used),
            "usage": if total > 0 { used as f64 / total as f64 * 100.0 } else { 0.0 },
        },
        "storages": storages,
        "storage_count": records.len(),
        "enabled_storage_count": records.iter().filter(|r| r.enabled).count(),
        "nodes": vfs_stats.nodes,
        "tasks": task_stats,
        "io": io,
        "memory": {
            "used": vfs_stats.memory_used,
            "limit": state.vfs.memory_limit(),
        },
        "cache": {
            "hits": cache_hits,
            "misses": cache_misses,
            "entries": cache_entries,
            "ttl": state.vfs.cache().ttl(),
        },
        "events": event_list,
        "webdav": {
            "enabled": state.webdav_enabled.load(std::sync::atomic::Ordering::Relaxed),
            "path": state.dav_base(),
            "users": webdav_users,
        },
        "mount": {
            "path": state.cfg.mount.path,
            "auto_mount": state.cfg.mount.auto_mount,
            "read_only": state.cfg.mount.read_only,
        },
    }))
}

pub async fn bandwidth(State(state): State<ServerState>, _auth: AuthUser) -> ApiResult<Value> {
    let snapshot = state.vfs.io().snapshot();
    ok(json!(snapshot))
}

pub async fn events(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<EventQuery>,
) -> ApiResult<Value> {
    let list = match query.since {
        Some(seq) => {
            state
                .vfs
                .event_since(seq, query.limit.unwrap_or(200))
                .await?
        }
        None => state.vfs.recent_events(query.limit.unwrap_or(50)).await?,
    };
    ok(json!({ "events": list, "seq": state.vfs.stats().await.events }))
}

pub async fn events_stream(
    State(state): State<ServerState>,
    _auth: AuthUser,
) -> Sse<impl Stream<Item = std::result::Result<Event, Infallible>>> {
    let rx = state.vfs.subscribe_events();
    let stream = futures::stream::unfold(rx, |mut rx| async move {
        loop {
            match rx.recv().await {
                Ok(event) => {
                    let data = serde_json::to_string(&event).unwrap_or_else(|_| "{}".into());
                    let item = Event::default().event("file").data(data);
                    return Some((Ok(item), rx));
                }
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(skipped, "SSE 事件订阅落后，已跳过部分事件");
                    continue;
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => return None,
            }
        }
    });
    Sse::new(stream).keep_alive(
        KeepAlive::new()
            .interval(Duration::from_secs(15))
            .text("ping"),
    )
}

/// 保留：给需要返回空响应的路由使用。
#[allow(dead_code)]
pub fn empty() -> Response {
    Response::new(axum::body::Body::empty())
}
