//! inode 分配、映射与 SQLite 持久化。
//!
//! 云端没有 POSIX inode，本层维护 `inode <-> (mount_id, file_id)` 的双向映射，
//! 并持久化 POSIX 属性、目录同步时间与加密标记。

use crate::storage::FileMeta;
use crate::utils::db::{ms_to_system, now_ms, system_to_ms, Db};
use crate::utils::error::{FluxError, Result};
use sqlx::Row;
use std::time::SystemTime;

pub const ROOT_INODE: i64 = 1;
pub const ROOT_MOUNT_ID: &str = "__root__";
pub const VIRTUAL_MOUNT_ID: &str = "__virtual__";

/// 数据库中的节点记录。
#[derive(Debug, Clone)]
pub struct NodeRecord {
    pub inode: i64,
    pub mount_id: String,
    pub file_id: String,
    pub parent_inode: i64,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub created_at: i64,
    pub modified_at: i64,
    pub content_hash: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub nlink: u32,
    pub encrypted: bool,
    pub synced_at: Option<i64>,
}

impl NodeRecord {
    pub fn is_virtual(&self) -> bool {
        self.mount_id == VIRTUAL_MOUNT_ID || self.mount_id == ROOT_MOUNT_ID
    }

    pub fn created_system(&self) -> SystemTime {
        ms_to_system(self.created_at)
    }

    pub fn modified_system(&self) -> SystemTime {
        ms_to_system(self.modified_at)
    }

    pub fn to_meta(&self) -> FileMeta {
        let mut meta = if self.is_dir {
            FileMeta::directory(self.file_id.clone(), self.name.clone(), String::new())
        } else {
            FileMeta::file(
                self.file_id.clone(),
                self.name.clone(),
                String::new(),
                self.size,
            )
        };
        meta.created_at = self.created_system();
        meta.modified_at = self.modified_system();
        meta.content_hash = self.content_hash.clone();
        meta
    }
}

/// 新建节点参数。
pub struct NewNode {
    pub mount_id: String,
    pub file_id: String,
    pub parent_inode: i64,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub created_at: i64,
    pub modified_at: i64,
    pub content_hash: Option<String>,
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub encrypted: bool,
}

pub struct InodeStore {
    db: Db,
}

impl InodeStore {
    pub fn new(db: Db) -> Self {
        Self { db }
    }

    pub fn db(&self) -> &Db {
        &self.db
    }

    /// 保证根 inode 存在（固定为 1）。
    pub async fn ensure_root(&self) -> Result<i64> {
        let now = now_ms();
        sqlx::query(
            "INSERT OR IGNORE INTO nodes
             (inode, mount_id, file_id, parent_inode, name, is_dir, size, created_at, modified_at,
              uid, gid, mode, nlink, encrypted, synced_at)
             VALUES (1, ?, '/', 0, '/', 1, 0, ?, ?, 0, 0, 493, 2, 0, ?)",
        )
        .bind(ROOT_MOUNT_ID)
        .bind(now)
        .bind(now)
        .bind(now)
        .execute(self.db.pool())
        .await?;
        Ok(ROOT_INODE)
    }

    pub async fn insert(&self, node: NewNode) -> Result<i64> {
        let result = sqlx::query(
            "INSERT INTO nodes
             (mount_id, file_id, parent_inode, name, is_dir, size, created_at, modified_at,
              content_hash, uid, gid, mode, nlink, encrypted, synced_at)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, ?, 1, ?, ?)",
        )
        .bind(&node.mount_id)
        .bind(&node.file_id)
        .bind(node.parent_inode)
        .bind(&node.name)
        .bind(if node.is_dir { 1i64 } else { 0 })
        .bind(node.size as i64)
        .bind(node.created_at)
        .bind(node.modified_at)
        .bind(node.content_hash.as_deref())
        .bind(node.uid as i64)
        .bind(node.gid as i64)
        .bind(node.mode as i64)
        .bind(if node.encrypted { 1i64 } else { 0 })
        .bind(if node.is_dir { Some(now_ms()) } else { None })
        .execute(self.db.pool())
        .await?;
        Ok(result.last_insert_rowid())
    }

    pub async fn get(&self, inode: i64) -> Result<NodeRecord> {
        let row = sqlx::query("SELECT * FROM nodes WHERE inode = ?")
            .bind(inode)
            .fetch_optional(self.db.pool())
            .await?
            .ok_or_else(|| FluxError::NotFound(format!("inode {inode} 不存在")))?;
        Ok(row_to_node(&row))
    }

    pub async fn try_get(&self, inode: i64) -> Result<Option<NodeRecord>> {
        let row = sqlx::query("SELECT * FROM nodes WHERE inode = ?")
            .bind(inode)
            .fetch_optional(self.db.pool())
            .await?;
        Ok(row.as_ref().map(row_to_node))
    }

    pub async fn find_child(&self, parent: i64, name: &str) -> Result<Option<NodeRecord>> {
        let row = sqlx::query("SELECT * FROM nodes WHERE parent_inode = ? AND name = ? LIMIT 1")
            .bind(parent)
            .bind(name)
            .fetch_optional(self.db.pool())
            .await?;
        Ok(row.as_ref().map(row_to_node))
    }

    pub async fn find_by_file(&self, mount_id: &str, file_id: &str) -> Result<Option<NodeRecord>> {
        let row = sqlx::query("SELECT * FROM nodes WHERE mount_id = ? AND file_id = ? LIMIT 1")
            .bind(mount_id)
            .bind(file_id)
            .fetch_optional(self.db.pool())
            .await?;
        Ok(row.as_ref().map(row_to_node))
    }

    pub async fn find_mount_root(&self, mount_id: &str) -> Result<Option<NodeRecord>> {
        let row = sqlx::query("SELECT * FROM nodes WHERE mount_id = ? ORDER BY inode ASC LIMIT 1")
            .bind(mount_id)
            .fetch_optional(self.db.pool())
            .await?;
        Ok(row.as_ref().map(row_to_node))
    }

    pub async fn children(&self, parent: i64) -> Result<Vec<NodeRecord>> {
        let rows = sqlx::query(
            "SELECT * FROM nodes WHERE parent_inode = ?
             ORDER BY is_dir DESC, name COLLATE NOCASE ASC",
        )
        .bind(parent)
        .fetch_all(self.db.pool())
        .await?;
        Ok(rows.iter().map(row_to_node).collect())
    }

    pub async fn child_count(&self, parent: i64) -> Result<i64> {
        Ok(
            sqlx::query_scalar("SELECT COUNT(*) FROM nodes WHERE parent_inode = ?")
                .bind(parent)
                .fetch_one(self.db.pool())
                .await?,
        )
    }

    pub async fn update_from_meta(
        &self,
        inode: i64,
        meta: &FileMeta,
        synced_at: Option<i64>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE nodes SET file_id = ?, name = ?, is_dir = ?, size = ?, created_at = ?,
             modified_at = ?, content_hash = ?, synced_at = COALESCE(?, synced_at)
             WHERE inode = ?",
        )
        .bind(&meta.file_id)
        .bind(&meta.name)
        .bind(if meta.is_dir { 1i64 } else { 0 })
        .bind(meta.size as i64)
        .bind(system_to_ms(meta.created_at))
        .bind(system_to_ms(meta.modified_at))
        .bind(meta.content_hash.as_deref())
        .bind(synced_at)
        .bind(inode)
        .execute(self.db.pool())
        .await?;
        Ok(())
    }

    pub async fn update_file_id(&self, inode: i64, file_id: &str) -> Result<()> {
        sqlx::query("UPDATE nodes SET file_id = ? WHERE inode = ?")
            .bind(file_id)
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    pub async fn update_size(&self, inode: i64, size: u64, modified_at: i64) -> Result<()> {
        sqlx::query("UPDATE nodes SET size = ?, modified_at = ? WHERE inode = ?")
            .bind(size as i64)
            .bind(modified_at)
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    pub async fn set_attrs(
        &self,
        inode: i64,
        uid: Option<u32>,
        gid: Option<u32>,
        mode: Option<u32>,
    ) -> Result<()> {
        sqlx::query(
            "UPDATE nodes SET uid = COALESCE(?, uid), gid = COALESCE(?, gid), mode = COALESCE(?, mode)
             WHERE inode = ?",
        )
        .bind(uid.map(|v| v as i64))
        .bind(gid.map(|v| v as i64))
        .bind(mode.map(|v| v as i64))
        .bind(inode)
        .execute(self.db.pool())
        .await?;
        Ok(())
    }

    pub async fn set_encrypted(&self, inode: i64, encrypted: bool) -> Result<()> {
        sqlx::query("UPDATE nodes SET encrypted = ? WHERE inode = ?")
            .bind(if encrypted { 1i64 } else { 0 })
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    pub async fn mark_synced(&self, inode: i64, at: i64) -> Result<()> {
        sqlx::query("UPDATE nodes SET synced_at = ? WHERE inode = ?")
            .bind(at)
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    pub async fn rename(&self, inode: i64, new_parent: i64, new_name: &str) -> Result<()> {
        sqlx::query("UPDATE nodes SET parent_inode = ?, name = ? WHERE inode = ?")
            .bind(new_parent)
            .bind(new_name)
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    pub async fn delete(&self, inode: i64) -> Result<()> {
        if inode == ROOT_INODE {
            return Err(FluxError::PermissionDenied("不能删除根目录".into()));
        }
        sqlx::query("DELETE FROM file_props WHERE inode = ?")
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        sqlx::query("DELETE FROM nodes WHERE inode = ?")
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    /// 递归删除子树，返回删除的 inode 数量。
    pub async fn delete_subtree(&self, inode: i64) -> Result<u64> {
        if inode == ROOT_INODE {
            return Err(FluxError::PermissionDenied("不能删除根目录".into()));
        }
        let result = sqlx::query(
            "WITH RECURSIVE sub(inode) AS (
                SELECT ?
                UNION ALL
                SELECT n.inode FROM nodes n JOIN sub s ON n.parent_inode = s.inode
             )
             DELETE FROM nodes WHERE inode IN (SELECT inode FROM sub)",
        )
        .bind(inode)
        .execute(self.db.pool())
        .await?;
        sqlx::query("DELETE FROM file_props WHERE inode NOT IN (SELECT inode FROM nodes)")
            .execute(self.db.pool())
            .await?;
        Ok(result.rows_affected())
    }

    /// 删除某个云盘挂载树（云盘被移除时调用）。
    pub async fn delete_mount_tree(&self, mount_id: &str) -> Result<u64> {
        let root = self.find_mount_root(mount_id).await?;
        match root {
            Some(node) => self.delete_subtree(node.inode).await,
            None => Ok(0),
        }
    }

    /// 逐级创建虚拟目录（用于 `mount_path = /a/b` 这类多级挂载点）。
    pub async fn ensure_virtual_path(&self, path: &str) -> Result<i64> {
        let mut current = ROOT_INODE;
        if path == "/" || path.is_empty() {
            return Ok(current);
        }
        let mut built = String::new();
        for segment in path.trim_matches('/').split('/') {
            if segment.is_empty() {
                continue;
            }
            if let Some(existing) = self.find_child(current, segment).await? {
                if !existing.is_dir {
                    return Err(FluxError::Conflict(format!(
                        "挂载路径冲突，{built}/{segment} 已存在同名文件"
                    )));
                }
                current = existing.inode;
                built.push('/');
                built.push_str(segment);
                continue;
            }
            built.push('/');
            built.push_str(segment);
            let now = now_ms();
            let inode = self
                .insert(NewNode {
                    mount_id: VIRTUAL_MOUNT_ID.to_string(),
                    file_id: built.clone(),
                    parent_inode: current,
                    name: segment.to_string(),
                    is_dir: true,
                    size: 0,
                    created_at: now,
                    modified_at: now,
                    content_hash: None,
                    uid: 0,
                    gid: 0,
                    mode: 0o755,
                    encrypted: false,
                })
                .await?;
            current = inode;
        }
        Ok(current)
    }

    /// 由 inode 反向拼接绝对路径。
    pub async fn path_of(&self, inode: i64) -> Result<String> {
        if inode == ROOT_INODE {
            return Ok("/".into());
        }
        let mut parts = Vec::new();
        let mut current = inode;
        for _ in 0..256 {
            let node = self.get(current).await?;
            if node.inode == ROOT_INODE {
                break;
            }
            parts.push(node.name);
            current = node.parent_inode;
            if current == 0 {
                break;
            }
        }
        parts.reverse();
        if parts.is_empty() {
            Ok("/".into())
        } else {
            Ok(format!("/{}", parts.join("/")))
        }
    }

    /// 查找路径对应的节点（逐级 lookup，不访问云端）。
    pub async fn find_path(&self, path: &str) -> Result<Option<NodeRecord>> {
        let mut current = ROOT_INODE;
        if path == "/" || path.is_empty() {
            return self.try_get(current).await;
        }
        for segment in path.trim_matches('/').split('/') {
            if segment.is_empty() {
                continue;
            }
            match self.find_child(current, segment).await? {
                Some(node) => current = node.inode,
                None => return Ok(None),
            }
        }
        self.try_get(current).await
    }

    pub async fn update_parent(&self, inode: i64, parent: i64) -> Result<()> {
        sqlx::query("UPDATE nodes SET parent_inode = ? WHERE inode = ?")
            .bind(parent)
            .bind(inode)
            .execute(self.db.pool())
            .await?;
        Ok(())
    }

    pub async fn count_nodes(&self) -> Result<i64> {
        Ok(sqlx::query_scalar("SELECT COUNT(*) FROM nodes")
            .fetch_one(self.db.pool())
            .await?)
    }
}

fn row_to_node(row: &sqlx::sqlite::SqliteRow) -> NodeRecord {
    NodeRecord {
        inode: row.get("inode"),
        mount_id: row.get("mount_id"),
        file_id: row.get("file_id"),
        parent_inode: row.get("parent_inode"),
        name: row.get("name"),
        is_dir: row.get::<i64, _>("is_dir") != 0,
        size: row.get::<i64, _>("size").max(0) as u64,
        created_at: row.get("created_at"),
        modified_at: row.get("modified_at"),
        content_hash: row.get("content_hash"),
        uid: row.get::<i64, _>("uid").max(0) as u32,
        gid: row.get::<i64, _>("gid").max(0) as u32,
        mode: row.get::<i64, _>("mode").max(0) as u32,
        nlink: row.get::<i64, _>("nlink").max(1) as u32,
        encrypted: row.get::<i64, _>("encrypted") != 0,
        synced_at: row.get("synced_at"),
    }
}

/// 判断权限位是否包含写权限。
pub fn is_writable_mode(mode: u32) -> bool {
    mode & 0o222 != 0
}
