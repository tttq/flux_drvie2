//! 文件变更通知事件总线。
//!
//! 通过 VFS 发生的所有变更（FUSE / WebDAV / 管理后台）都会生成事件：
//! - 广播给前端 SSE 订阅者；
//! - 持久化到 `events` 表，支持按 seq 增量拉取（兼容 inotify 语义的轮询订阅）；
//! - 目录刷新时对云端差异补发事件。

use crate::utils::db::{ms_to_system, now_ms, Db};
use crate::utils::error::Result;
use serde::Serialize;
use sqlx::Row;
use std::sync::atomic::{AtomicU64, Ordering};
use tokio::sync::broadcast;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum EventKind {
    Create,
    Modify,
    Delete,
    Move,
    Attr,
    Refresh,
}

impl EventKind {
    pub fn as_str(&self) -> &'static str {
        match self {
            EventKind::Create => "create",
            EventKind::Modify => "modify",
            EventKind::Delete => "delete",
            EventKind::Move => "move",
            EventKind::Attr => "attr",
            EventKind::Refresh => "refresh",
        }
    }

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "create" => Some(EventKind::Create),
            "modify" => Some(EventKind::Modify),
            "delete" => Some(EventKind::Delete),
            "move" => Some(EventKind::Move),
            "attr" => Some(EventKind::Attr),
            "refresh" => Some(EventKind::Refresh),
            _ => None,
        }
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct FileEvent {
    pub seq: u64,
    pub ts: i64,
    pub time: String,
    pub kind: EventKind,
    pub inode: Option<i64>,
    pub parent_inode: Option<i64>,
    pub name: Option<String>,
    pub old_parent: Option<i64>,
    pub old_name: Option<String>,
    pub mount_id: Option<String>,
    pub source: String,
}

#[derive(Debug, Clone, Default)]
pub struct EventDraft {
    pub kind: Option<EventKind>,
    pub inode: Option<i64>,
    pub parent_inode: Option<i64>,
    pub name: Option<String>,
    pub old_parent: Option<i64>,
    pub old_name: Option<String>,
    pub mount_id: Option<String>,
    pub source: String,
}

pub struct EventBus {
    tx: broadcast::Sender<FileEvent>,
    seq: AtomicU64,
    db: Db,
    capacity: i64,
}

impl EventBus {
    pub async fn new(db: Db, capacity: i64) -> Result<Self> {
        let max: Option<i64> = sqlx::query_scalar("SELECT MAX(seq) FROM events")
            .fetch_one(db.pool())
            .await?;
        let (tx, _) = broadcast::channel(512);
        Ok(Self {
            tx,
            seq: AtomicU64::new(max.unwrap_or(0).max(0) as u64),
            db,
            capacity: capacity.max(100),
        })
    }

    pub fn subscribe(&self) -> broadcast::Receiver<FileEvent> {
        self.tx.subscribe()
    }

    pub fn publish(&self, draft: EventDraft) -> FileEvent {
        let seq = self.seq.fetch_add(1, Ordering::SeqCst) + 1;
        let ts = now_ms();
        let event = FileEvent {
            seq,
            ts,
            time: chrono::DateTime::<chrono::Local>::from(ms_to_system(ts))
                .format("%Y-%m-%d %H:%M:%S")
                .to_string(),
            kind: draft.kind.unwrap_or(EventKind::Modify),
            inode: draft.inode,
            parent_inode: draft.parent_inode,
            name: draft.name,
            old_parent: draft.old_parent,
            old_name: draft.old_name,
            mount_id: draft.mount_id,
            source: if draft.source.is_empty() {
                "vfs".into()
            } else {
                draft.source
            },
        };
        let _ = self.tx.send(event.clone());
        let db = self.db.clone();
        let persist = event.clone();
        let capacity = self.capacity;
        tokio::spawn(async move {
            let result = sqlx::query(
                "INSERT INTO events (seq, ts, kind, inode, parent_inode, name, old_parent, old_name, mount_id, source)
                 VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(persist.seq as i64)
            .bind(persist.ts)
            .bind(persist.kind.as_str())
            .bind(persist.inode)
            .bind(persist.parent_inode)
            .bind(persist.name.as_deref())
            .bind(persist.old_parent)
            .bind(persist.old_name.as_deref())
            .bind(persist.mount_id.as_deref())
            .bind(&persist.source)
            .execute(db.pool())
            .await;
            if let Err(err) = result {
                tracing::warn!("事件持久化失败: {err}");
            }
            let _ =
                sqlx::query("DELETE FROM events WHERE seq <= (SELECT MAX(seq) - ? FROM events)")
                    .bind(capacity)
                    .execute(db.pool())
                    .await;
        });
        event
    }

    pub async fn recent(&self, limit: i64) -> Result<Vec<FileEvent>> {
        let rows = sqlx::query(
            "SELECT seq, ts, kind, inode, parent_inode, name, old_parent, old_name, mount_id, source
             FROM events ORDER BY seq DESC LIMIT ?",
        )
        .bind(limit.clamp(1, 500))
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows.iter().map(row_to_event).collect())
    }

    pub async fn since(&self, seq: i64, limit: i64) -> Result<Vec<FileEvent>> {
        let rows = sqlx::query(
            "SELECT seq, ts, kind, inode, parent_inode, name, old_parent, old_name, mount_id, source
             FROM events WHERE seq > ? ORDER BY seq ASC LIMIT ?",
        )
        .bind(seq.max(0))
        .bind(limit.clamp(1, 1000))
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows.iter().map(row_to_event).collect())
    }

    pub fn current_seq(&self) -> u64 {
        self.seq.load(Ordering::SeqCst)
    }
}

fn row_to_event(row: &sqlx::sqlite::SqliteRow) -> FileEvent {
    let ts: i64 = row.get("ts");
    let kind: String = row.get("kind");
    FileEvent {
        seq: row.get::<i64, _>("seq").max(0) as u64,
        ts,
        time: chrono::DateTime::<chrono::Local>::from(ms_to_system(ts))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        kind: EventKind::parse(&kind).unwrap_or(EventKind::Modify),
        inode: row.get("inode"),
        parent_inode: row.get("parent_inode"),
        name: row.get("name"),
        old_parent: row.get("old_parent"),
        old_name: row.get("old_name"),
        mount_id: row.get("mount_id"),
        source: row.get("source"),
    }
}
