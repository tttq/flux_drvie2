-- 每个云盘挂载路径独立保存：云盘根目录、缓存开关、加密开关。
-- 存量云盘保持 root='/', cache=1, encrypt=0，避免升级后把明文目录误判为加密目录。
ALTER TABLE storages ADD COLUMN root_path TEXT NOT NULL DEFAULT '/';
ALTER TABLE storages ADD COLUMN root_file_id TEXT;
ALTER TABLE storages ADD COLUMN cache_enabled INTEGER NOT NULL DEFAULT 1;
ALTER TABLE storages ADD COLUMN encrypt_enabled INTEGER NOT NULL DEFAULT 0;
