-- 为已存在的数据库补齐数据完整性索引。
-- 0001 已包含这些索引（IF NOT EXISTS），本迁移保证从旧版本升级的库也会创建。
CREATE UNIQUE INDEX IF NOT EXISTS idx_nodes_parent_name ON nodes (parent_inode, name);
CREATE UNIQUE INDEX IF NOT EXISTS idx_storages_mount_path ON storages (mount_path);
