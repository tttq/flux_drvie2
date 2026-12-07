//! 后台任务：跨云复制、上传，支持进度、暂停/继续、取消与持久化。

use crate::config::{normalize_mount_path, AppConfig};
use crate::core::vfs::{TransferControl, VfsCore};
use crate::utils::db::{ms_to_system, now_ms, Db};
use crate::utils::error::{FluxError, Result};
use serde::Serialize;
use serde_json::{json, Value};
use sqlx::Row;
use std::collections::{HashMap, HashSet};
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::sync::{Notify, Semaphore};

#[derive(Debug, Clone, Serialize)]
pub struct TaskRecord {
    pub id: String,
    pub kind: String,
    pub name: String,
    pub source: String,
    pub target: String,
    pub total: u64,
    pub transferred: u64,
    pub status: String,
    pub error: Option<String>,
    pub speed: u64,
    pub options: Value,
    pub checkpoint: Option<String>,
    pub created_at: i64,
    pub updated_at: i64,
    pub finished_at: Option<i64>,
    pub progress: f64,
    pub created_time: String,
}

impl TaskRecord {
    pub fn is_active(&self) -> bool {
        matches!(self.status.as_str(), "pending" | "running" | "paused")
    }
}

struct RunningTask {
    control: TransferControl,
}

pub struct TaskManager {
    vfs: VfsCore,
    db: Db,
    cfg: Arc<AppConfig>,
    running: Arc<Mutex<HashMap<String, RunningTask>>>,
    claimed: Arc<Mutex<HashSet<String>>>,
    semaphore: Arc<Semaphore>,
    notify: Arc<Notify>,
}

impl TaskManager {
    pub fn new(vfs: VfsCore, db: Db, cfg: Arc<AppConfig>) -> Arc<Self> {
        Arc::new(Self {
            vfs,
            db,
            cfg: cfg.clone(),
            running: Arc::new(Mutex::new(HashMap::new())),
            claimed: Arc::new(Mutex::new(HashSet::new())),
            semaphore: Arc::new(Semaphore::new(cfg.tasks.max_concurrent.max(1) as usize)),
            notify: Arc::new(Notify::new()),
        })
    }

    /// 启动时把中断的任务标记为暂停，等待手动继续。
    pub async fn recover(&self) -> Result<()> {
        let result = sqlx::query(
            "UPDATE tasks SET status = 'paused', speed = 0, updated_at = ? WHERE status IN ('running', 'pending')",
        )
        .bind(now_ms())
        .execute(self.db.pool())
        .await?;
        if result.rows_affected() > 0 {
            tracing::info!(count = result.rows_affected(), "恢复任务：已标记为暂停");
        }
        Ok(())
    }

    pub async fn create_copy(
        self: &Arc<Self>,
        source: &str,
        target: &str,
        overwrite: bool,
    ) -> Result<TaskRecord> {
        let src = self.vfs.resolve_path(source).await?;
        let target_norm = normalize_mount_path(target);
        if src.is_dir
            && (src.path == "/"
                || target_norm == src.path
                || target_norm.starts_with(&format!("{}/", src.path)))
        {
            return Err(FluxError::Conflict(
                "目标目录不能位于源目录内部，否则会递归复制自身".into(),
            ));
        }
        // 目标必须是目录（不存在则创建）。
        let dst = self.vfs.ensure_dir_path(target).await?;
        if src.is_dir && (dst.path == src.path || dst.path.starts_with(&format!("{}/", src.path))) {
            return Err(FluxError::Conflict(
                "目标目录不能位于源目录内部，否则会递归复制自身".into(),
            ));
        }
        let id = uuid::Uuid::new_v4().to_string();
        let now = now_ms();
        let name = src.name.clone();
        let options = json!({ "overwrite": overwrite });
        sqlx::query(
            "INSERT INTO tasks (id, kind, name, source, target, total, transferred, status, error, speed, options, checkpoint, created_at, updated_at)
             VALUES (?, 'copy', ?, ?, ?, ?, 0, 'pending', NULL, 0, ?, NULL, ?, ?)",
        )
        .bind(&id)
        .bind(&name)
        .bind(source)
        .bind(target)
        .bind(src.size as i64)
        .bind(options.to_string())
        .bind(now)
        .bind(now)
        .execute(self.db.pool())
        .await?;
        let record = self.get(&id).await?;
        Self::spawn_run(self.clone(), id.clone());
        Ok(record)
    }

    fn spawn_run(manager: Arc<Self>, id: String) {
        tokio::spawn(async move {
            manager.run(id).await;
        });
    }

    async fn run(self: Arc<Self>, id: String) {
        {
            let mut claimed = self.claimed.lock().expect("tasks poisoned");
            if !claimed.insert(id.clone()) {
                return;
            }
        }
        let _claim = ClaimGuard {
            claimed: self.claimed.clone(),
            id: id.clone(),
        };
        let permit = match self.semaphore.clone().acquire_owned().await {
            Ok(permit) => permit,
            Err(_) => return,
        };
        let task = match self.get(&id).await {
            Ok(task) => task,
            Err(err) => {
                tracing::warn!(task = %id, "读取任务失败: {err}");
                return;
            }
        };
        if task.status == "paused" || task.status == "canceled" || task.status == "done" {
            drop(permit);
            return;
        }
        if let Err(err) = self.update_status(&id, "running", None).await {
            tracing::warn!("更新任务状态失败: {err}");
            drop(permit);
            return;
        }
        let src = match self.vfs.resolve_path(&task.source).await {
            Ok(node) => node,
            Err(err) => {
                self.finish_failed(&id, &format!("源路径不可用: {err}"))
                    .await;
                drop(permit);
                return;
            }
        };
        let dst = match self.vfs.ensure_dir_path(&task.target).await {
            Ok(node) => node,
            Err(err) => {
                self.finish_failed(&id, &format!("目标目录不可用: {err}"))
                    .await;
                drop(permit);
                return;
            }
        };
        let total = self.vfs.subtree_size(src.inode).await.unwrap_or(src.size);
        let _ = sqlx::query("UPDATE tasks SET total = ?, updated_at = ? WHERE id = ?")
            .bind(total as i64)
            .bind(now_ms())
            .bind(&id)
            .execute(self.db.pool())
            .await;

        let control = TransferControl::default();
        let resume = task
            .options
            .get("resume")
            .and_then(|v| v.as_bool())
            .unwrap_or(false);
        // 断点恢复按文件重新复制（每个文件本身是临时文件+改名原子落盘），
        // 进度从 0 重新统计，避免沿用旧的字节数导致超过 100%。
        control
            .progress
            .store(if resume { 0 } else { task.transferred }, Ordering::Relaxed);
        {
            let mut running = self.running.lock().expect("tasks poisoned");
            running.insert(
                id.clone(),
                RunningTask {
                    control: control.clone(),
                },
            );
        }
        // 入队后可能已被暂停/取消。
        if let Ok(latest) = self.get(&id).await {
            match latest.status.as_str() {
                "paused" => control.paused.store(true, Ordering::Relaxed),
                "canceled" => control.cancel.store(true, Ordering::Relaxed),
                _ => {}
            }
        }

        let updater = {
            let db = self.db.clone();
            let control = control.clone();
            let id_clone = id.clone();
            let notify = self.notify.clone();
            let manager_running = self.running.clone();
            tokio::spawn(async move {
                let mut last = control.progress.load(Ordering::Relaxed);
                loop {
                    tokio::select! {
                        _ = tokio::time::sleep(Duration::from_secs(1)) => {}
                        _ = notify.notified() => {}
                    }
                    let current = control.progress.load(Ordering::Relaxed);
                    let speed = current.saturating_sub(last);
                    last = current;
                    let _ = sqlx::query(
                        "UPDATE tasks SET transferred = ?, speed = ?, updated_at = ? WHERE id = ?",
                    )
                    .bind(current as i64)
                    .bind(speed as i64)
                    .bind(now_ms())
                    .bind(&id_clone)
                    .execute(db.pool())
                    .await;
                    if control.cancel.load(Ordering::Relaxed)
                        || !manager_running
                            .lock()
                            .expect("tasks poisoned")
                            .contains_key(&id_clone)
                    {
                        break;
                    }
                }
            })
        };

        let overwrite = task
            .options
            .get("overwrite")
            .and_then(|v| v.as_bool())
            .unwrap_or(false)
            || resume;
        let node_name = task.name.clone();
        let result = self
            .vfs
            .copy_entry(
                src.inode,
                dst.inode,
                &node_name,
                overwrite,
                Some(control.clone()),
                "task",
            )
            .await;

        {
            let mut running = self.running.lock().expect("tasks poisoned");
            running.remove(&id);
        }
        updater.abort();
        self.notify.notify_waiters();

        let canceled = control.cancel.load(Ordering::Relaxed);
        match result {
            Ok(_) if canceled => {
                self.update_status(&id, "canceled", None).await.ok();
            }
            Ok(_) => {
                let transferred = control.progress.load(Ordering::Relaxed).max(total);
                let _ = sqlx::query(
                    "UPDATE tasks SET status = 'done', transferred = ?, speed = 0, error = NULL, finished_at = ?, updated_at = ? WHERE id = ?",
                )
                .bind(transferred as i64)
                .bind(now_ms())
                .bind(now_ms())
                .bind(&id)
                .execute(self.db.pool())
                .await;
            }
            Err(err) => {
                if canceled {
                    self.update_status(&id, "canceled", None).await.ok();
                } else {
                    self.finish_failed(&id, &err.to_string()).await;
                }
            }
        }
        self.prune_finished().await;
        drop(permit);
    }

    async fn finish_failed(&self, id: &str, error: &str) {
        let _ = sqlx::query(
            "UPDATE tasks SET status = 'failed', error = ?, speed = 0, finished_at = ?, updated_at = ? WHERE id = ?",
        )
        .bind(error)
        .bind(now_ms())
        .bind(now_ms())
        .bind(id)
        .execute(self.db.pool())
        .await;
    }

    async fn update_status(&self, id: &str, status: &str, error: Option<&str>) -> Result<()> {
        sqlx::query(
            "UPDATE tasks SET status = ?, error = ?, speed = 0, updated_at = ? WHERE id = ?",
        )
        .bind(status)
        .bind(error)
        .bind(now_ms())
        .bind(id)
        .execute(self.db.pool())
        .await?;
        Ok(())
    }

    async fn prune_finished(&self) {
        let keep = self.cfg.tasks.keep_finished.max(10);
        let _ = sqlx::query(
            "DELETE FROM tasks WHERE status IN ('done', 'failed', 'canceled') AND id NOT IN (
                SELECT id FROM tasks WHERE status IN ('done', 'failed', 'canceled')
                ORDER BY created_at DESC LIMIT ?
             )",
        )
        .bind(keep)
        .execute(self.db.pool())
        .await;
    }

    pub async fn get(&self, id: &str) -> Result<TaskRecord> {
        let row = sqlx::query(
            "SELECT id, kind, name, source, target, total, transferred, status, error, speed, options,
                    checkpoint, created_at, updated_at, finished_at
             FROM tasks WHERE id = ?",
        )
        .bind(id)
        .fetch_optional(self.db.pool())
        .await?
        .ok_or_else(|| FluxError::NotFound(format!("任务 {id}")))?;
        Ok(row_to_task(&row))
    }

    pub async fn list(&self, limit: i64, status: Option<&str>) -> Result<Vec<TaskRecord>> {
        let rows = if let Some(status) = status {
            sqlx::query(
                "SELECT id, kind, name, source, target, total, transferred, status, error, speed, options,
                        checkpoint, created_at, updated_at, finished_at
                 FROM tasks WHERE status = ? ORDER BY created_at DESC LIMIT ?",
            )
            .bind(status)
            .bind(limit.clamp(1, 500))
            .fetch_all(self.db.pool())
            .await?
        } else {
            sqlx::query(
                "SELECT id, kind, name, source, target, total, transferred, status, error, speed, options,
                        checkpoint, created_at, updated_at, finished_at
                 FROM tasks ORDER BY created_at DESC LIMIT ?",
            )
            .bind(limit.clamp(1, 500))
            .fetch_all(self.db.pool())
            .await?
        };
        Ok(rows.iter().map(row_to_task).collect())
    }

    pub async fn pause(&self, id: &str) -> Result<TaskRecord> {
        let task = self.get(id).await?;
        if !task.is_active() {
            return Err(FluxError::Conflict("任务已结束".into()));
        }
        self.update_status(id, "paused", None).await?;
        if let Some(running) = self.running.lock().expect("tasks poisoned").get(id) {
            running.control.paused.store(true, Ordering::Relaxed);
        }
        self.notify.notify_waiters();
        self.get(id).await
    }

    pub async fn resume(self: &Arc<Self>, id: &str) -> Result<TaskRecord> {
        let task = self.get(id).await?;
        if task.status != "paused" {
            return Err(FluxError::Conflict("只有暂停的任务可以继续".into()));
        }
        let control = self
            .running
            .lock()
            .expect("tasks poisoned")
            .get(id)
            .map(|r| r.control.clone());
        if let Some(control) = control {
            control.paused.store(false, Ordering::Relaxed);
            control.notify.notify_waiters();
            self.update_status(id, "running", None).await?;
            self.notify.notify_waiters();
        } else {
            let mut options = task.options.clone();
            if !options.is_object() {
                options = json!({});
            }
            options["resume"] = json!(true);
            sqlx::query(
                "UPDATE tasks SET status = 'pending', options = ?, updated_at = ? WHERE id = ?",
            )
            .bind(options.to_string())
            .bind(now_ms())
            .bind(id)
            .execute(self.db.pool())
            .await?;
            Self::spawn_run(self.clone(), id.to_string());
        }
        self.get(id).await
    }

    pub async fn cancel(&self, id: &str) -> Result<TaskRecord> {
        let task = self.get(id).await?;
        if !task.is_active() {
            return Err(FluxError::Conflict("任务已结束".into()));
        }
        if let Some(running) = self.running.lock().expect("tasks poisoned").get(id) {
            running.control.cancel.store(true, Ordering::Relaxed);
            running.control.paused.store(false, Ordering::Relaxed);
            running.control.notify.notify_waiters();
        }
        self.update_status(id, "canceled", None).await?;
        self.notify.notify_waiters();
        self.get(id).await
    }

    pub async fn remove(&self, id: &str) -> Result<()> {
        if let Ok(task) = self.get(id).await {
            if task.is_active() {
                let _ = self.cancel(id).await;
            }
        }
        sqlx::query("DELETE FROM tasks WHERE id = ?")
            .bind(id)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    pub async fn clear_finished(&self) -> Result<u64> {
        let result =
            sqlx::query("DELETE FROM tasks WHERE status IN ('done', 'failed', 'canceled')")
                .execute(self.db.pool())
                .await?;
        Ok(result.rows_affected())
    }

    pub async fn stats(&self) -> TaskStats {
        let mut stats = TaskStats::default();
        if let Ok(rows) = sqlx::query("SELECT status, COUNT(*) AS count FROM tasks GROUP BY status")
            .fetch_all(self.db.pool())
            .await
        {
            for row in rows {
                let status: String = row.get("status");
                let count: i64 = row.get("count");
                match status.as_str() {
                    "running" => stats.running = count,
                    "pending" => stats.pending = count,
                    "paused" => stats.paused = count,
                    "done" => stats.done = count,
                    "failed" => stats.failed = count,
                    "canceled" => stats.canceled = count,
                    _ => {}
                }
                stats.total += count;
            }
        }
        if let Ok(Some((speed, transferred))) = sqlx::query_as::<_, (i64, i64)>(
            "SELECT COALESCE(SUM(CASE WHEN status = 'running' THEN speed ELSE 0 END), 0),
                    COALESCE(SUM(transferred), 0) FROM tasks",
        )
        .fetch_optional(self.db.pool())
        .await
        {
            stats.speed = speed.max(0) as u64;
            stats.transferred = transferred.max(0) as u64;
        }
        stats
    }
}

#[derive(Debug, Default, Clone, Serialize)]
pub struct TaskStats {
    pub total: i64,
    pub running: i64,
    pub pending: i64,
    pub paused: i64,
    pub done: i64,
    pub failed: i64,
    pub canceled: i64,
    pub speed: u64,
    pub transferred: u64,
}

struct ClaimGuard {
    claimed: Arc<Mutex<HashSet<String>>>,
    id: String,
}

impl Drop for ClaimGuard {
    fn drop(&mut self) {
        if let Ok(mut claimed) = self.claimed.lock() {
            claimed.remove(&self.id);
        }
    }
}

fn row_to_task(row: &sqlx::sqlite::SqliteRow) -> TaskRecord {
    let total: i64 = row.get("total");
    let transferred: i64 = row.get("transferred");
    let created_at: i64 = row.get("created_at");
    let options: String = row.try_get("options").unwrap_or_else(|_| "{}".into());
    let status: String = row.get("status");
    let progress = if status == "done" {
        100.0
    } else if total > 0 {
        (transferred as f64 / total as f64 * 100.0).min(100.0)
    } else {
        0.0
    };
    TaskRecord {
        id: row.get("id"),
        kind: row.get("kind"),
        name: row.get("name"),
        source: row.get("source"),
        target: row.get("target"),
        total: total.max(0) as u64,
        transferred: transferred.max(0) as u64,
        status,
        error: row.get("error"),
        speed: row.get::<i64, _>("speed").max(0) as u64,
        options: serde_json::from_str(&options).unwrap_or_else(|_| json!({})),
        checkpoint: row.get("checkpoint"),
        created_at,
        updated_at: row.get("updated_at"),
        finished_at: row.get("finished_at"),
        progress,
        created_time: chrono::DateTime::<chrono::Local>::from(ms_to_system(created_at))
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
    }
}
