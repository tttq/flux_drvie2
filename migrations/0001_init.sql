-- flux_drive2 初始 schema
-- 所有时间戳均为 Unix 毫秒。

PRAGMA foreign_keys = ON;

CREATE TABLE IF NOT EXISTS storages (
    id           TEXT PRIMARY KEY,
    name         TEXT NOT NULL,
    provider     TEXT NOT NULL,
    config       TEXT NOT NULL,
    mount_path   TEXT NOT NULL,
    enabled      INTEGER NOT NULL DEFAULT 1,
    created_at   INTEGER NOT NULL,
    updated_at   INTEGER NOT NULL,
    last_error   TEXT,
    last_sync_at INTEGER
);

CREATE TABLE IF NOT EXISTS nodes (
    inode        INTEGER PRIMARY KEY AUTOINCREMENT,
    mount_id     TEXT NOT NULL,
    file_id      TEXT NOT NULL,
    parent_inode INTEGER NOT NULL DEFAULT 0,
    name         TEXT NOT NULL,
    is_dir       INTEGER NOT NULL DEFAULT 0,
    size         INTEGER NOT NULL DEFAULT 0,
    created_at   INTEGER NOT NULL,
    modified_at  INTEGER NOT NULL,
    content_hash TEXT,
    uid          INTEGER NOT NULL DEFAULT 0,
    gid          INTEGER NOT NULL DEFAULT 0,
    mode         INTEGER NOT NULL DEFAULT 420,
    nlink        INTEGER NOT NULL DEFAULT 1,
    encrypted    INTEGER NOT NULL DEFAULT 0,
    synced_at    INTEGER,
    UNIQUE (mount_id, file_id)
);

CREATE INDEX IF NOT EXISTS idx_nodes_parent ON nodes (parent_inode);
CREATE INDEX IF NOT EXISTS idx_nodes_mount ON nodes (mount_id);
CREATE INDEX IF NOT EXISTS idx_nodes_name ON nodes (parent_inode, name);
CREATE UNIQUE INDEX IF NOT EXISTS idx_nodes_parent_name ON nodes (parent_inode, name);
CREATE UNIQUE INDEX IF NOT EXISTS idx_storages_mount_path ON storages (mount_path);

CREATE TABLE IF NOT EXISTS mounts (
    id          TEXT PRIMARY KEY,
    name        TEXT NOT NULL,
    storage_id  TEXT,
    vfs_path    TEXT NOT NULL DEFAULT '/',
    path        TEXT NOT NULL,
    options     TEXT NOT NULL DEFAULT '{}',
    status      TEXT NOT NULL DEFAULT 'stopped',
    last_error  TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS webdav_users (
    id            TEXT PRIMARY KEY,
    username      TEXT NOT NULL UNIQUE,
    password_hash TEXT NOT NULL,
    root_path     TEXT NOT NULL DEFAULT '/',
    read_only     INTEGER NOT NULL DEFAULT 0,
    enabled       INTEGER NOT NULL DEFAULT 1,
    created_at    INTEGER NOT NULL
);

CREATE TABLE IF NOT EXISTS tasks (
    id          TEXT PRIMARY KEY,
    kind        TEXT NOT NULL,
    name        TEXT NOT NULL,
    source      TEXT NOT NULL,
    target      TEXT NOT NULL,
    total       INTEGER NOT NULL DEFAULT 0,
    transferred INTEGER NOT NULL DEFAULT 0,
    status      TEXT NOT NULL DEFAULT 'pending',
    error       TEXT,
    speed       INTEGER NOT NULL DEFAULT 0,
    options     TEXT NOT NULL DEFAULT '{}',
    checkpoint  TEXT,
    created_at  INTEGER NOT NULL,
    updated_at  INTEGER NOT NULL,
    finished_at INTEGER
);

CREATE INDEX IF NOT EXISTS idx_tasks_status ON tasks (status, created_at DESC);

CREATE TABLE IF NOT EXISTS audit_log (
    id      INTEGER PRIMARY KEY AUTOINCREMENT,
    ts      INTEGER NOT NULL,
    actor   TEXT NOT NULL,
    source  TEXT NOT NULL DEFAULT 'api',
    action  TEXT NOT NULL,
    target  TEXT NOT NULL,
    detail  TEXT,
    ip      TEXT,
    status  TEXT NOT NULL DEFAULT 'ok'
);

CREATE INDEX IF NOT EXISTS idx_audit_ts ON audit_log (ts DESC);

CREATE TABLE IF NOT EXISTS events (
    seq          INTEGER PRIMARY KEY AUTOINCREMENT,
    ts           INTEGER NOT NULL,
    kind         TEXT NOT NULL,
    inode        INTEGER,
    parent_inode INTEGER,
    name         TEXT,
    old_parent   INTEGER,
    old_name     TEXT,
    mount_id     TEXT,
    source       TEXT NOT NULL
);

CREATE INDEX IF NOT EXISTS idx_events_seq ON events (seq DESC);

CREATE TABLE IF NOT EXISTS file_props (
    inode INTEGER NOT NULL,
    name  TEXT NOT NULL,
    value TEXT NOT NULL,
    PRIMARY KEY (inode, name)
);

CREATE TABLE IF NOT EXISTS settings (
    key   TEXT PRIMARY KEY,
    value TEXT NOT NULL
);

CREATE TABLE IF NOT EXISTS quota_cache (
    storage_id TEXT PRIMARY KEY,
    total      INTEGER NOT NULL,
    used       INTEGER NOT NULL,
    updated_at INTEGER NOT NULL
);
