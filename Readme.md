# flux_drive2 多云虚拟文件系统开发实现文档（Rust + Topcoat）

本方案采用 **Rust 实现全部核心逻辑（虚拟文件系统、FUSE 挂载、WebDAV 服务、后端 API）**，搭配 **Topcoat 构建轻量化 Web 管理后台**，实现对标 CloudDrive2 的全量多云盘挂载与管理能力，项目正式命名为 `flux_drive2`。系统支持阿里云盘、115 网盘、百度网盘等主流云盘，可直接部署于飞牛 OS 等 Linux/NAS 平台。本文档覆盖完整代码目录结构、前端布局与样式规范、全链路性能优化体系、扩展能力规划与工程最佳实践，形成可直接落地的产品级技术方案。

---

## 一、项目概述

### 1.1 核心目标

打造一个用户态多云统一虚拟文件系统，向上通过系统级挂载、标准网络协议、可视化管理后台提供多入口访问能力，向下统一适配各家云盘 Open API，将云端对象存储模拟为完整的 POSIX 文件系统，实现云端文件无需下载即可本地直接读写、跨云统一管理、全链路可视化运维。

### 1.2 技术栈定位

- **后端核心**：Rust 全异步架构，覆盖虚拟文件系统、云盘适配、协议出口、管理 API
- **管理前端**：Topcoat 轻量 CSS 组件库 + 原生 JS，构建无重型框架依赖的 Web 管理界面
- **部署形态**：单二进制文件打包（前端静态资源内嵌），开箱即用，适配 NAS 轻量化部署需求

### 1.3 全量能力清单

| 能力分类 | 具体功能 |
| --- | --- |
| 多云盘统一管理 | 多账号多网盘统一纳管、统一文件操作语义、授权凭证加密管理 |
| 本地挂载能力 | FUSE 原生挂载、完整 POSIX 属性支持、随机读写、多用户访问控制 |
| 网络协议出口 | 标准 WebDAV 服务、多用户权限隔离、只读模式、匿名访问 |
| 高性能传输 | 多线程分片读取、流式随机写入、按需范围请求、零前置下载修改 |
| 跨云调度能力 | 云盘间直传复制、基于哈希的秒传、不落地本地磁盘、断点续传 |
| 安全加密能力 | 文件名+内容端到端加密、独立加密目录、商用级加密算法 |
| 可视化管理 | Topcoat 管理后台、仪表盘监控、云盘/挂载/任务配置、访问审计 |
| 系统集成 | 元数据持久化缓存、文件变更通知、进程级访问控制 |

---

## 二、整体架构设计

采用五层解耦架构，各层通过统一 Trait/接口交互，新增云盘、新增协议、新增前端页面均无需修改核心逻辑，前端静态资源通过 `rust_embed` 内嵌到二进制中。

### 2.1 五层架构模型

```
┌───────────────────────────────────────────────────────────┐
│  前端交互层  Topcoat 管理后台  │  第三方 WebDAV/FUSE 客户端  │
├───────────────────────────────────────────────────────────┤
│  接口出口层   FUSE 挂载   │   WebDAV 服务   │  REST API    │
├───────────────────────────────────────────────────────────┤
│  核心 VFS 层  目录树管理 │ 元数据缓存 │ 读写调度 │ 加密系统 │
│             权限控制 │ 跨云调度 │ 变更通知 │ 访问审计       │
├───────────────────────────────────────────────────────────┤
│  云盘适配层  统一 Storage Provider Trait                    │
│  阿里云盘  115网盘  百度网盘 天翼云盘  S3  WebDAV 本地目录  │
├───────────────────────────────────────────────────────────┤
│  基础组件层  HTTP客户端 │ 数据库 │ 加密库 │ 日志 │ 静态资源  │
└───────────────────────────────────────────────────────────┘
```

### 2.2 各层核心职责

1. **基础组件层**：提供通用底层能力，包括异步 HTTP 客户端、SQLite 元数据存储、加密算法库、结构化日志、前端静态资源内嵌管理。
2. **云盘适配层**：定义统一存储提供者抽象，每个云盘独立实现适配，屏蔽各家 API 差异，向上输出标准化文件操作语义。
3. **核心 VFS 层**：系统核心大脑，维护统一虚拟目录树，管理 inode 映射、元数据缓存、读写调度、加密解密、跨云任务、权限校验、变更事件。
4. **接口出口层**：将核心能力标准化暴露，包括内核级 FUSE 挂载、标准 WebDAV 网络协议、管理后台 REST 接口。
5. **前端交互层**：基于 Topcoat 构建轻量化 Web 管理界面，提供仪表盘、云盘管理、挂载配置、任务监控、系统设置等可视化操作能力。

### 2.3 典型数据流

#### 场景1：文件读取（飞牛音乐播放云端音乐）

1. 飞牛音乐调用系统 `read()` 读取挂载目录文件
2. 内核 FUSE 模块将请求转发至用户态 Rust 进程
3. 核心 VFS 层校验元数据与权限，调用对应云盘适配器
4. 云盘适配器通过 HTTP 发起范围请求，获取指定分片数据
5. 数据沿链路原路返回，应用层无感知云端属性

#### 场景2：可视化配置（Topcoat 后台添加阿里云盘）

1. 用户在 Topcoat 管理界面选择云盘类型，点击“授权登录”并在官方页面选择扫码、短信验证码或账号密码完成登录
2. 前端通过 REST API 将请求发送至 axum 后端
3. 后端调用云盘适配层完成授权校验，生成云盘实例
4. 实例注册至存储管理器，同步更新元数据缓存与挂载配置
5. 前端接收响应，刷新界面展示新增云盘

---

## 三、技术选型

全部采用 Rust 生态成熟稳定库，前端采用轻量化方案，兼顾性能、安全性与部署便捷性。

| 模块 | 选型 Crate / 技术 | 说明 |
| --- | --- | --- |
| 异步运行时 | `tokio` | 全异步多线程调度，支撑高并发 IO 场景 |
| FUSE 挂载 | `fuser` | Rust 生态成熟的 FUSE 实现，仅 Unix 启用；Windows 使用 WebDAV |
| Web 框架 | `axum` + `hyper` | 高性能异步 Web 框架，承载 WebDAV 与管理后台 API |
| HTTP 客户端 | `reqwest` | 异步连接池、范围请求、重试退避，适配云盘 API 调用 |
| 元数据存储 | `sqlx` + `SQLite` | 编译期 SQL 校验，零运行时开销，持久化 inode 与属性 |
| 加密算法 | `chacha20poly1305` + `aes-gcm` + `argon2` | 内容加密、文件名加密、密钥派生全覆盖 |
| 静态资源内嵌 | `rust_embed` | 将 Topcoat 前端页面、样式、脚本打包进二进制，单文件部署 |
| 前端 UI | Topcoat 0.10 | 轻量 CSS 组件库，提供按钮、表单、表格、导航等标准化组件 |
| 前端交互 | 原生 JavaScript + Fetch API | 无框架依赖，体积小加载快，适配 NAS 低性能设备 |
| 错误处理 | `thiserror` + `anyhow` | 自定义错误类型 + 灵活错误传播 |
| 日志监控 | `tracing` + `tracing-subscriber` | 结构化日志，支持性能埋点与链路追踪 |
| 配置管理 | `serde` + `toml` | 配置文件序列化与反序列化 |
| 哈希计算 | `sha1` + `sha2` + `md-5` | 适配各家云盘秒传哈希算法 |
| 缓存组件 | `lru` + `moka` | 内存 LRU 缓存、高并发缓存实现 |

---

## 四、项目代码目录结构

采用标准 Rust 工程化目录组织，前后端分离管理，模块化分层清晰，便于扩展与维护。

```
flux_drive2/
├── src/                     # Rust 后端核心源码
│   ├── main.rs             # 程序主入口，CLI 参数解析与服务启动
│   ├── cli.rs              # 命令行参数定义（clap 实现）
│   ├── config.rs           # 配置文件加载、校验与全局配置管理
│   ├── core/               # 核心 VFS 层（系统核心）
│   │   ├── mod.rs          # 模块导出
│   │   ├── vfs.rs          # 虚拟文件系统核心调度
│   │   ├── inode.rs        # inode 分配、映射与持久化
│   │   ├── meta_cache.rs   # 元数据多级缓存实现
│   │   ├── io_scheduler.rs # 读写调度器（分片、并发、流控）
│   │   ├── encrypt.rs      # 加密文件系统中间件
│   │   ├── permission.rs   # POSIX 权限校验与进程访问控制
│   │   └── event.rs        # 文件变更通知事件总线
│   ├── storage/            # 云盘适配层
│   │   ├── mod.rs
│   │   ├── traits.rs       # StorageProvider 统一抽象 Trait
│   │   ├── manager.rs      # 云盘实例工厂与生命周期管理
│   │   ├── aliyundrive.rs  # 阿里云盘 Open 协议适配
│   │   ├── pan115.rs       # 115 网盘协议适配
│   │   ├── baidupan.rs     # 百度网盘开放平台适配
│   │   ├── tianyi.rs       # 天翼云盘适配
│   │   ├── local.rs        # 本地文件夹适配
│   │   └── webdav_client.rs # WebDAV 协议存储适配
│   ├── protocols/          # 协议出口层
│   │   ├── mod.rs
│   │   ├── fuse.rs         # FUSE 文件系统挂载实现
│   │   └── webdav_server.rs # WebDAV 协议服务端实现
│   ├── server/             # Web 管理后台服务
│   │   ├── mod.rs
│   │   ├── router.rs       # REST API 总路由定义
│   │   ├── middleware.rs   # 鉴权、日志、跨域中间件
│   │   ├── handlers/       # 各业务接口处理器
│   │   │   ├── dashboard.rs
│   │   │   ├── storage.rs
│   │   │   ├── mount.rs
│   │   │   ├── task.rs
│   │   │   └── setting.rs
│   │   └── frontend.rs     # 前端静态资源内嵌与分发
│   └── utils/              # 通用工具组件
│       ├── mod.rs
│       ├── error.rs        # 统一错误类型定义
│       ├── hash.rs         # 多哈希算法封装
│       ├── http_client.rs  # 统一 HTTP 客户端（限流、重试）
│       ├── db.rs           # SQLite 连接池与基础封装
│       └── stream.rs       # 流式读写工具函数
├── assets/                  # 前端静态资源（Topcoat 管理后台）
│   ├── index.html          # 单页应用主入口
│   ├── css/
│   │   ├── topcoat.min.css # Topcoat 官方组件库
│   │   └── custom.css      # 业务自定义样式
│   ├── js/
│   │   ├── api.js          # REST API 请求封装
│   │   ├── app.js          # 页面路由与全局逻辑
│   │   └── pages/          # 各页面业务脚本
│   │       ├── dashboard.js
│   │       ├── storage.js
│   │       ├── mount.js
│   │       ├── task.js
│   │       └── setting.js
│   └── images/             # 图标、占位图等静态资源
├── migrations/              # SQLite 数据库迁移脚本
├── config.example.toml     # 示例配置文件
├── Cargo.toml              # Rust 项目依赖与元信息
├── Cargo.lock
└── README.md
```

### 目录设计说明

1. **分层解耦**：严格按照架构分层组织代码，`storage`、`core`、`protocols` 三层单向依赖，避免循环引用。
2. **可扩展性**：新增云盘仅需在 `storage` 目录添加适配文件，注册到 `manager` 即可，上层逻辑零修改。
3. **单二进制部署**：`assets` 目录下所有前端资源通过 `rust_embed` 编译时内嵌，最终产物仅一个可执行文件。
4. **可测试性**：核心逻辑与外部依赖分离，Trait 抽象便于单元测试 Mock。

---

## 五、核心模块详细设计与实现

### 5.1 云盘适配层：统一 Storage Provider Trait

支持多云盘的核心抽象，所有云盘均实现该 Trait，上层逻辑完全无需感知底层云盘差异。

#### 5.1.1 核心抽象定义

```
use async_trait::async_trait;
use bytes::Bytes;
use std::time::SystemTime;

/// 云盘文件元数据
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct FileMeta {
    pub file_id: String,
    pub name: String,
    pub is_dir: bool,
    pub size: u64,
    pub created_at: SystemTime,
    pub modified_at: SystemTime,
    pub content_hash: Option<String>,
    pub parent_id: String,
}

/// 云盘存储提供者统一接口
#[async_trait]
pub trait StorageProvider: Send + Sync {
    fn provider_type(&self) -> &'static str;
    async fn refresh_auth(&mut self) -> Result<(), StorageError>;
    async fn list_dir(&self, dir_id: &str) -> Result<Vec<FileMeta>, StorageError>;
    async fn get_meta(&self, file_id: &str) -> Result<FileMeta, StorageError>;
    
    // 随机读核心：范围读取
    async fn read_range(
        &self,
        file_id: &str,
        offset: u64,
        length: u64,
    ) -> Result<Bytes, StorageError>;

    async fn create_dir(&self, parent_id: &str, name: &str) -> Result<FileMeta, StorageError>;
    
    // 流式上传，支持分片
    async fn upload_file(
        &self,
        parent_id: &str,
        name: &str,
        size: u64,
        data: Box<dyn tokio::io::AsyncRead + Unpin + Send>,
    ) -> Result<FileMeta, StorageError>;

    async fn delete(&self, file_id: &str) -> Result<(), StorageError>;
    async fn move_file(
        &self,
        file_id: &str,
        target_parent_id: &str,
        new_name: Option<&str>,
    ) -> Result<FileMeta, StorageError>;

    // 秒传校验
    async fn check_rapid_upload(
        &self,
        parent_id: &str,
        name: &str,
        content_hash: &str,
        size: u64,
    ) -> Result<Option<String>, StorageError>;
}
```

#### 5.1.2 存储管理器

采用工厂模式动态管理多云盘实例，支持运行时增删、授权刷新、故障隔离。

```
pub struct StorageManager {
    providers: std::collections::HashMap<String, Box<dyn StorageProvider>>,
}

impl StorageManager {
    pub fn register_provider(&mut self, mount_id: String, provider: Box<dyn StorageProvider>) {
        self.providers.insert(mount_id, provider);
    }

    pub fn get_provider(&self, mount_id: &str) -> Option<&dyn StorageProvider> {
        self.providers.get(mount_id).map(|p| p.as_ref())
    }

    pub async fn refresh_all_auth(&mut self) -> Result<(), StorageError> {
        for provider in self.providers.values_mut() {
            provider.refresh_auth().await?;
        }
        Ok(())
    }
}
```

### 5.2 核心 VFS 层

维护统一虚拟目录树，实现 inode 映射、元数据缓存、读写调度、权限控制，是整个系统的核心。

#### 5.2.1 inode 与属性管理

云盘原生无 POSIX inode 概念，本地维护虚拟映射并持久化：

- 每个文件/目录分配唯一 64 位 inode 编号
- SQLite 持久化 `inode <-> 云盘文件ID <-> 挂载点` 映射
- 目录树懒加载，首次访问时从云盘拉取并缓存
- POSIX 属性（uid/gid/权限位）本地持久化，重启不丢失

```
#[derive(Debug, Clone)]
pub struct VfsNode {
    pub inode: u64,
    pub mount_id: String,
    pub file_id: String,
    pub meta: FileMeta,
    pub children: Option<Vec<u64>>,
    pub attr: PosixAttr,
}

#[derive(Debug, Clone)]
pub struct PosixAttr {
    pub uid: u32,
    pub gid: u32,
    pub mode: u32,
    pub nlink: u32,
}
```

#### 5.2.2 读写调度器

统一管控所有读写请求，实现并发控制、分片合并、流量控制：

- **读取侧**：自动拆分大请求为分片，并发调用云盘范围接口，有序拼接返回；支持预读策略，提升拖动响应速度
- **写入侧**：维护偏移量写入缓冲区，支持随机写流式拼接，文件关闭时触发完整上传
- **流控侧**：单云盘配置最大并发请求数，实现指数退避重试，规避风控限速

#### 5.2.3 加密文件系统

实现端到端透明加密，写入自动加密、读取自动解密，上层应用无感知。

- 文件名加密：AES-256-CTR + Base64 编码，适配云盘文件名长度限制
- 文件内容加密：ChaCha20-Poly1305 流加密，支持随机访问，无需解密全文件即可读取指定片段
- 密钥管理：基于用户密码通过 Argon2 派生主密钥，每个文件使用独立 nonce
- 实现形态：VFS 层与云盘适配层之间插入加密中间件，不侵入原有逻辑
- 兼容历史明文：开启加密的挂载点会同时显示云端已有的明文文件（例如在官方 App 上传的内容）；通过挂载点新写入的文件仍按加密保存。加密目录与普通目录之间移动/复制会被拒绝，避免文件名和内容状态不一致

### 5.3 FUSE 挂载层

基于 `fuser` 实现系统级挂载，将虚拟文件系统对接内核，输出为本地可访问目录。

#### 5.3.1 核心 Trait 实现

```
use fuser::{Filesystem, Request, ReplyEntry, ReplyAttr, ReplyData, ReplyDirectory};
use std::ffi::OsStr;

pub struct CloudFuseFs {
    vfs: Arc<VfsCore>,
    config: MountConfig,
}

impl Filesystem for CloudFuseFs {
    // 查询文件属性（stat 系统调用）
    fn lookup(&mut self, _req: &Request, parent: u64, name: &OsStr, reply: ReplyEntry) {
        // 从 VFS 查询父目录下文件，转换为 FUSE 属性格式返回
    }

    // 读取目录（readdir 系统调用）
    fn readdir(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, mut reply: ReplyDirectory) {
        // 获取目录子节点，按 offset 分页返回
    }

    // 随机读取文件核心实现
    fn read(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, size: u32, _flags: i32, _lock_owner: Option<u64>, reply: ReplyData) {
        // 映射 inode 到云盘文件，调用 VFS 范围读取接口返回数据
    }

    // 随机写入文件核心实现
    fn write(&mut self, _req: &Request, ino: u64, _fh: u64, offset: i64, data: &[u8], _write_flags: u32, _flags: i32, _lock_owner: Option<u64>, reply: fuser::ReplyWrite) {
        // 写入缓冲区，文件关闭时触发流式拼接上传
    }

    // 其余：create、mkdir、unlink、rmdir、rename、setattr 等
}
```

#### 5.3.2 权限与多用户控制

- 挂载参数支持 `allow_other`，对应 FUSE 内核配置，放开多用户访问；若系统未开启 `user_allow_other`，会自动退回单用户挂载并在日志中说明，避免直接挂载失败。
- 挂载前检查运行环境：`/dev/fuse` 是否存在且可打开、非 root 进程是否能找到 `fusermount3`/`fusermount`。不满足时管理后台直接显示具体原因，不再返回“挂载成功”却留下空目录。
- `mount` 接口等待 `fuser::Session` 真正建立后才返回成功，并持有后台会话句柄；卸载或进程退出时才释放，避免“接口成功、目录为空”。
- 通过 `PosixAttr` 统一映射文件 uid/gid/权限位，适配飞牛 OS 应用沙箱权限
- 支持进程级访问黑白名单，管控哪些应用可访问挂载目录

### 5.4 WebDAV 服务层

基于 `axum` 实现标准 WebDAV 协议（RFC 4918），为飞牛远程挂载、第三方播放器提供网络访问入口。

#### 5.4.1 协议实现范围

- 目录操作：`PROPFIND`、`MKCOL`、`DELETE`、`MOVE`、`COPY`
- 文件操作：`GET`、`HEAD`、`PUT`、`DELETE`、`PROPPATCH`
- 核心能力：支持 Range 头实现断点续传与随机读取

#### 5.4.2 权限体系

- 支持 HTTP Basic Auth，独立 WebDAV 用户体系
- 单用户可配置独立根目录、读写/只读权限
- 支持匿名访问，单独配置访问范围与权限

### 5.5 Topcoat Web 管理后台

分为后端 API 与前端界面两部分，实现全可视化配置与监控，是用户日常操作的核心入口。

#### 5.5.1 后端 REST API

基于 axum 实现标准化接口，覆盖全量管理能力：

| 接口分组 | 核心能力 |
| --- | --- |
| 仪表盘接口 | 返回系统状态、存储总量、活跃任务、带宽速率 |
| 云盘管理接口 | 云盘增删、官方 OAuth 授权、授权刷新、容量查询、云盘内文件夹浏览 |
| 挂载管理接口 | 默认挂载点配置、FUSE 挂载参数（allow_other、UID/GID）、挂载状态控制 |
| 初始化接口 | 登录后读取 `GET /api/setup/status`，通过 `POST /api/setup/mount` 持久化默认挂载点 |
| WebDAV 接口 | 服务启停、用户管理、权限配置、访问日志 |
| 任务管理接口 | 跨云复制、上传、下载任务查询、暂停、取消 |
| 系统设置接口 | 缓存配置、并发参数、临时目录、日志级别 |

#### 5.5.2 前端设计原则

- **轻量化优先**：无 Vue/React 等重型框架，原生 JS + Topcoat CSS，整体资源体积 < 500KB
- **功能导向**：贴合 NAS 管理场景，信息密度高，操作路径短
- **响应式适配**：适配桌面端与移动端浏览器，手机可直接配置管理
- **风格统一**：严格遵循 Topcoat 设计规范，不做过度自定义样式

#### 5.5.3 前端整体布局

采用「顶部导航栏 + 左侧侧边栏 + 主内容区」的经典管理后台布局，全量使用 Topcoat 原生组件实现，无第三方布局框架依赖。

##### 布局结构说明

- **顶部导航栏（Header）**：固定顶部，高度 48px，承载品牌标识、全局运行状态、系统设置入口
- **侧边导航栏（Sidebar）**：固定左侧，宽度 220px，承载全量功能菜单导航，支持选中态高亮
- **主内容区（Main）**：自适应剩余宽度，内边距 24px，所有业务页面内容在此区域渲染
- **响应式规则**：屏幕宽度小于 768px 时，侧边栏自动隐藏，通过顶部汉堡按钮唤出，主内容区全宽展示

##### 布局骨架代码（index.html 核心结构）

```
<!DOCTYPE html>
<html lang="zh-CN">
<head>
  <meta charset="UTF-8">
  <meta name="viewport" content="width=device-width, initial-scale=1.0">
  <title>flux_drive2 管理后台</title>
  <link rel="stylesheet" href="css/topcoat.min.css">
  <link rel="stylesheet" href="css/custom.css">
</head>
<body>
  <!-- 顶部导航栏 -->
  <header class="topcoat-navigation-bar">
    <div class="topcoat-navigation-bar__item left">
      <button class="topcoat-icon-button--quiet" id="menuToggle">
        <span class="topcoat-icon topcoat-icon--menu"></span>
      </button>
      <h1 class="topcoat-navigation-bar__title">flux_drive2</h1>
    </div>
    <div class="topcoat-navigation-bar__item right">
      <span class="status-dot status-success"></span>
      <span class="status-text">服务运行中</span>
      <button class="topcoat-button--quiet">设置</button>
    </div>
  </header>

  <div class="layout-container">
    <!-- 左侧侧边导航 -->
    <aside class="sidebar" id="sidebar">
      <nav class="topcoat-list">
        <a href="#/dashboard" class="topcoat-list__item active">
          <span class="nav-icon">📊</span>
          <span>仪表盘</span>
        </a>
        <a href="#/storage" class="topcoat-list__item">
          <span class="nav-icon">☁️</span>
          <span>云存储</span>
        </a>
        <a href="#/mount" class="topcoat-list__item">
          <span class="nav-icon">📁</span>
          <span>挂载管理</span>
        </a>
        <a href="#/task" class="topcoat-list__item">
          <span class="nav-icon">📋</span>
          <span>任务中心</span>
        </a>
        <a href="#/webdav" class="topcoat-list__item">
          <span class="nav-icon">🔗</span>
          <span>WebDAV</span>
        </a>
        <a href="#/setting" class="topcoat-list__item">
          <span class="nav-icon">⚙️</span>
          <span>系统设置</span>
        </a>
      </nav>
    </aside>

    <!-- 主内容区 -->
    <main class="main-content" id="app">
      <!-- 页面内容由 JS 动态渲染 -->
    </main>
  </div>

  <script src="js/app.js"></script>
  <script src="js/api.js"></script>
</body>
</html>
```

##### 配套基础样式（custom.css 布局部分）

```
/* 全局重置 */
* {
  margin: 0;
  padding: 0;
  box-sizing: border-box;
}

body {
  font-family: -apple-system, BlinkMacSystemFont, "Segoe UI", Roboto, sans-serif;
  background: #f5f5f5;
  color: #333;
}

/* 顶部导航栏 */
.topcoat-navigation-bar {
  position: fixed;
  top: 0;
  left: 0;
  right: 0;
  z-index: 100;
  height: 48px;
  background: #fff;
  border-bottom: 1px solid #e5e5e5;
}

.topcoat-navigation-bar__title {
  font-size: 16px;
  font-weight: 600;
  margin-left: 12px;
}

/* 布局容器 */
.layout-container {
  display: flex;
  padding-top: 48px;
  min-height: 100vh;
}

/* 侧边栏 */
.sidebar {
  width: 220px;
  flex-shrink: 0;
  background: #fff;
  border-right: 1px solid #e5e5e5;
  position: fixed;
  top: 48px;
  bottom: 0;
  left: 0;
  overflow-y: auto;
}

.topcoat-list {
  border: none;
}

.topcoat-list__item {
  display: flex;
  align-items: center;
  gap: 12px;
  padding: 12px 20px;
  border: none;
  cursor: pointer;
  text-decoration: none;
  color: #333;
}

.topcoat-list__item.active {
  background: #e8f1ff;
  color: #2d89ef;
  border-left: 3px solid #2d89ef;
}

.nav-icon {
  font-size: 16px;
  width: 20px;
  text-align: center;
}

/* 主内容区 */
.main-content {
  flex: 1;
  margin-left: 220px;
  padding: 24px;
}

/* 卡片通用样式 */
.topcoat-card {
  background: #fff;
  border: 1px solid #e5e5e5;
  border-radius: 4px;
  padding: 20px;
  margin-bottom: 20px;
}

.card-title {
  font-size: 15px;
  font-weight: 600;
  margin-bottom: 16px;
}

.card-header {
  display: flex;
  justify-content: space-between;
  align-items: center;
  margin-bottom: 16px;
}

/* 响应式适配 */
@media (max-width: 768px) {
  .sidebar {
    transform: translateX(-100%);
    transition: transform 0.2s;
  }
  .sidebar.show {
    transform: translateX(0);
  }
  .main-content {
    margin-left: 0;
    padding: 16px;
  }
}
```

#### 5.5.4 前端展示样式规范

##### 1. 配色体系

基于 Topcoat 默认极简风格定制，适配 NAS 工具类产品的专业感：

| 色彩角色 | 色值 | 使用场景 |
| --- | --- | --- |
| 主色调 | `#2d89ef` | 主按钮、选中态、链接、进度条 |
| 成功色 | `#00a300` | 运行中、成功状态、容量正常 |
| 警告色 | `#e3a21a` | 警告提示、任务进行中 |
| 错误色 | `#ee1111` | 错误状态、授权失效、任务失败 |
| 背景色 | `#f5f5f5` | 页面全局背景 |
| 卡片背景 | `#ffffff` | 内容卡片、表单容器 |
| 边框色 | `#e5e5e5` | 分割线、卡片边框、输入框边框 |
| 主文本 | `#333333` | 标题、正文内容 |
| 次要文本 | `#666666` | 辅助说明、次要信息 |

##### 2. 组件使用规范

严格复用 Topcoat 原生组件，保持一致性：

- **按钮**：主操作使用 `.topcoat-button--cta`，次要操作使用 `.topcoat-button`，危险操作使用 `.topcoat-button--quiet` 配错误色
- **表单**：输入框使用 `.topcoat-text-input`，开关使用 `.topcoat-toggle`，下拉选择使用 `.topcoat-select`
- **表格**：数据列表使用 `.topcoat-table`，支持斑马纹、hover 高亮
- **进度条**：基于 Topcoat 进度条组件扩展，支持展示上传/下载/任务进度

#### 5.5.5 核心页面实现示例

##### 仪表盘页面核心结构

```
<div class="dashboard">
  <!-- 数据概览卡片组 -->
  <div class="card-row">
    <div class="info-card topcoat-card">
      <div class="card-label">总存储容量</div>
      <div class="card-value" id="totalStorage">26.3 TB</div>
      <div class="card-sub">已用 1.9 TB</div>
    </div>
    <div class="info-card topcoat-card">
      <div class="card-label">已挂载云盘</div>
      <div class="card-value" id="storageCount">3 个</div>
      <div class="card-sub text-success">全部正常</div>
    </div>
    <div class="info-card topcoat-card">
      <div class="card-label">活跃任务</div>
      <div class="card-value" id="activeTask">2 个</div>
      <div class="card-sub">下载 1 / 上传 1</div>
    </div>
  </div>

  <!-- 实时带宽监控 -->
  <div class="topcoat-card">
    <h3 class="card-title">实时传输速率</h3>
    <div class="speed-row">
      <div class="speed-item">
        <span class="speed-label">下载</span>
        <span class="speed-value" id="downloadSpeed">12.5 MB/s</span>
      </div>
      <div class="speed-item">
        <span class="speed-label">上传</span>
        <span class="speed-value" id="uploadSpeed">3.2 MB/s</span>
      </div>
    </div>
  </div>

  <!-- 任务列表 -->
  <div class="topcoat-card">
    <div class="card-header">
      <h3 class="card-title">最近任务</h3>
      <button class="topcoat-button--quiet">查看全部</button>
    </div>
    <table class="topcoat-table">
      <thead>
        <tr>
          <th>任务名称</th>
          <th>类型</th>
          <th>进度</th>
          <th>状态</th>
        </tr>
      </thead>
      <tbody id="taskList">
        <!-- JS 动态渲染 -->
      </tbody>
    </table>
  </div>
</div>
```

##### 云盘添加表单逻辑（storage.js 片段）

```
// 渲染添加云盘弹窗
function renderAddStorageModal() {
  const modal = document.createElement('div');
  modal.className = 'modal-mask';
  modal.innerHTML = `
    <div class="modal-content topcoat-card">
      <h3>添加云存储</h3>
      <div class="form-group">
        <label>云盘类型</label>
        <select class="topcoat-select" id="storageType">
          <option value="aliyundrive_open">阿里云盘 Open</option>
          <option value="pan115">115 网盘</option>
          <option value="baidupan">百度网盘</option>
        </select>
      </div>
      <div class="form-group">
        <label>显示名称</label>
        <input type="text" class="topcoat-text-input" id="storageName" placeholder="我的阿里云盘">
      </div>
      <div class="form-group">
        <label>Refresh Token</label>
        <input type="text" class="topcoat-text-input" id="refreshToken" placeholder="请输入授权 Token">
      </div>
      <div class="form-actions">
        <button class="topcoat-button" onclick="closeModal()">取消</button>
        <button class="topcoat-button--cta" onclick="submitStorage()">确认添加</button>
      </div>
    </div>
  `;
  document.body.appendChild(modal);
}
```

---

## 六、关键技术深度实现

### 6.1 多线程分片并发读取

实现高性能读取，充分利用带宽，对标 CD2 多线程读取能力。

```
async fn concurrent_read(
    provider: &dyn StorageProvider,
    file_id: &str,
    offset: u64,
    total_len: u64,
    chunk_size: u64,
    max_concurrent: usize,
) -> Result<Bytes, StorageError> {
    // 拆分读取分片
    let chunks = split_chunks(offset, total_len, chunk_size);
    let semaphore = Arc::new(tokio::sync::Semaphore::new(max_concurrent));
    let mut tasks = Vec::new();

    // 限流并发发起范围请求
    for (off, len) in chunks {
        let permit = semaphore.clone().acquire_owned().await.unwrap();
        let file_id = file_id.to_string();
        let provider = provider.clone_box();
        tasks.push(tokio::spawn(async move {
            let _permit = permit;
            provider.read_range(&file_id, off, len).await
        }));
    }

    // 按序拼接结果
    let mut result = Vec::with_capacity(total_len as usize);
    for task in tasks {
        result.extend_from_slice(&task.await??);
    }

    Ok(Bytes::from(result))
}
```

### 6.2 零前置下载随机写入

修改大文件中间片段无需下载完整原文件，对标 CD2 核心优势：

1. 维护文件写入位图，记录已修改的偏移区间
2. 文件关闭触发上传时，启动流式拼接流水线：
   - 从文件头开始遍历，未修改区间从云端读取分片
   - 已修改区间读取本地写入缓冲区
   - 边读边拼接，同步计算文件哈希，流式上传至云盘
   - 全程无需本地存储完整原文件
3. 上传完成后替换云端原文件，更新元数据缓存

### 6.3 跨云复制与秒传

1. **秒传链路**：从源盘获取文件哈希与大小 → 调用目标盘秒传校验接口 → 校验通过直接创建文件引用，零流量完成
2. **直传链路**：无法秒传时，启动边下边传流水线，数据仅在内存流转，不落地本地磁盘，支持断点续传与任务持久化

### 6.4 文件变更通知

实现兼容 inotify 的文件变更事件机制：

- 经 VFS 层发生的文件操作（挂载、WebDAV、管理后台）均生成变更事件
- 支持第三方应用订阅，适配媒体库自动扫描场景
- 云端手动变更可通过目录刷新触发差异比对，补发生成事件

---

## 七、全链路性能优化体系

从元数据、IO、网络、内存、系统、前端六个维度构建完整优化体系，保障挂载体验接近本地磁盘。

### 7.1 元数据缓存优化

元数据操作是云盘挂载的最高频场景，也是延迟的主要来源，采用多级缓存策略降低 API 调用。

1. **两级缓存架构**
   - 一级内存缓存：基于 `moka` 实现高并发 LRU 缓存，缓存热点目录与文件元数据，默认容量 10000 条，TTL 可配置
   - 二级持久化缓存：SQLite 存储全量目录元数据，重启后无需重新拉取，大幅提升首次加载速度
2. **目录预加载**：访问父目录时，自动异步预加载子目录的元数据，降低后续访问延迟
3. **智能过期策略**：支持按目录单独配置缓存 TTL，常用媒体目录设置较长缓存，频繁修改的目录设置短 TTL
4. **增量刷新**：刷新目录时对比云端与本地缓存差异，只更新变动条目，减少全量拉取开销

### 7.2 IO 读写性能优化

1. **动态分片读取**：根据网络带宽自动调整分片大小，高带宽环境 8~~16MB 大分片减少请求数，弱网环境 1~~2MB 小分片提升成功率
2. **智能预读策略**：顺序读取时自动预读后续分片，拖动进度条等随机读取时关闭预读，平衡带宽占用与响应速度
3. **写入合并优化**：短时间内的小范围写入自动合并为一次大写入，减少上传次数，降低云盘 API 调用频率
4. **零拷贝数据传递**：全程使用 `Bytes` 零拷贝字节容器，避免数据在各层之间复制，降低 CPU 与内存开销
5. **异步预分配**：大文件写入前预申请临时空间，避免写入过程中磁盘空间不足导致失败

### 7.3 网络传输优化

1. **连接池复用**：基于 `reqwest` 内置连接池，单云盘保持长连接复用，减少 TCP 握手与 TLS 握手开销
2. **指数退避重试**：网络请求失败时自动指数退避重试，区分临时性错误与永久性错误，提升弱网稳定性
3. **并发限流控制**：单云盘配置最大并发请求数，支持令牌桶算法限流，避免触发云盘风控限速
4. **DNS 缓存优化**：本地缓存 DNS 解析结果，减少重复解析开销
5. **传输压缩**：元数据请求开启 gzip 压缩，降低响应体体积，提升目录列表加载速度

### 7.4 内存与资源优化

1. **缓冲区池化**：使用对象池复用读写缓冲区，避免频繁内存分配与释放，减少堆内存碎片
2. **内存上限管控**：配置全局读写缓冲区最大内存占用，超出阈值时自动降级为单线程读取，避免大文件操作耗尽系统内存
3. **资源自动回收**：空闲文件句柄、闲置云盘连接自动释放，长期后台运行无内存泄漏
4. **流式处理**：跨云复制、文件上传下载全程流式处理，数据仅在内存中流转分片，不加载完整文件

### 7.5 系统级优化

1. **FUSE 参数调优**
   - 开启 `kernel_cache` 让内核缓存文件内容，重复读取直接命中内核缓存
   - 调整 `max_readahead` 增大预读窗口，提升顺序读取性能
   - 开启 `auto_invalidate_data` 自动失效过期缓存，平衡一致性与性能
2. **异步 IO 模型**：全链路采用 Tokio 异步调度，充分利用多核 CPU，高并发场景下吞吐量远超同步模型
3. **CPU 亲和性配置**：高负载场景下可绑定核心，减少上下文切换开销
4. **进程优先级调优**：挂载进程设置合适的 IO 优先级，避免与系统其他进程争抢资源

### 7.6 前端性能优化

1. **资源内嵌压缩**：编译时将前端资源 gzip 压缩后内嵌到二进制，减少磁盘 IO，提升首屏加载速度
2. **按需渲染**：长列表采用虚拟滚动，只渲染可视区域 DOM，大文件目录列表不卡顿
3. **接口缓存**：仪表盘、配置类接口设置客户端缓存，避免重复请求
4. **最小化重绘重排**：批量更新 DOM，减少页面重绘次数，保证低性能设备上的流畅度

---

## 八、主流云盘适配实现指南

### 8.1 阿里云盘 Open

- 授权：官方登录页授权。点击“授权登录”后弹出阿里云盘官方登录页，支持扫码、短信验证码、账号密码三种方式；登录页把凭证回传给 FluxDrive 后自动写回，不再要求用户填写开放平台 Client ID / Client Secret / 回调地址
- 续期：后台每 5 分钟检查，令牌剩余不足 15 分钟时自动刷新；失败写入 `last_error`
- 核心能力：官方开放 API，支持完整文件操作、分片上传、范围下载
- 秒传：SHA1 哈希校验，与 115 网盘算法兼容，支持跨盘秒传
- 适配要点：实现请求限流与退避重试，规避接口频率限制；网页登录得到的 refresh_token 通过 OpenList 社区“在线 API”换成开放平台 access_token（默认 `https://api.oplist.org/alicloud/renewapi`，可用 `FLUXDRIVE_ALIYUN_TOKEN_PROXY` 指向可信公益节点或自建中转）
- 隐私说明：扫码、短信验证码和账号密码都在阿里云盘官方登录页输入，FluxDrive 不接触账号密码；由于不要求用户登记开放平台应用，令牌刷新会经上述 OpenList 中转服务，仅发送 refresh_token，不发送账号密码。若不愿依赖第三方，可自建同协议中转并替换 `FLUXDRIVE_ALIYUN_TOKEN_PROXY`
- 重要限制：阿里云盘会对“没有经过开放平台 OAuth 授权”的令牌返回 `403 Forbidden`（`User not authorized to operate on the specified APIs you need access by oauth`）。中转服务不可用、或对方拒绝为你的令牌换取开放平台令牌时，网页登录虽然成功，后续仍然不能读写文件。遇到这条错误请按 8.6 的指引改用开放平台应用凭证或 OpenList + WebDAV 方案。
- 浏览器限制：父页面无法读取跨域 iframe（`passport.aliyundrive.com`）的 Cookie、localStorage 或 DOM，**也无法向其中注入脚本**（访问 `iframe.contentWindow.document` 会直接抛 `SecurityError`），这是浏览器同源策略，不是配置问题。FluxDrive 通过官方页 `postMessage` 的 `loginResult`（含 `bizExt`）解析凭证；如果某些浏览器/风控场景下官方页不返回该消息，可改用弹框内的“应用内扫码”，或“从飞牛导入”已挂载目录，或使用带 WebView 的桌面壳。

### 8.2 115 网盘

- 授权：官方 OAuth 授权页登录，支持短信验证码/账号密码（115 官方页禁止 iframe 嵌入，会打开一个官方登录窗口）；也可在应用内用 115 App 扫码。Access Token / Refresh Token 自动写回，用户无需填写 AppID
- 凭证：刷新产生的新 Token 会加密回写数据库，重启后无需重新扫码
- 核心能力：官方开放 API，支持完整文件操作与大文件分片上传
- 适配要点：下载链接有效期短，需按需实时获取；网页版 Cookie 模式未启用，避免 Cookie 泄露与 webapi 风控

### 8.3 百度网盘

- 授权：官方设备码授权，内置公开客户端身份；点击“授权登录”后打开百度官方页面，输入页面上的验证码并确认，凭证自动写回，不再要求填写 AppKey / SecretKey / 回调地址
- 续期：后台按令牌剩余时间自动续期，失败写入 `last_error` 并在云盘列表提示
- 核心能力：开放平台 API，支持基础文件操作
- 秒传：MD5 + 分片 MD5 组合校验
- 适配要点：普通账号单连接限速，配合多线程分片读取提升速度

### 8.4 飞牛 fnOS 已挂载云盘导入

- 云盘管理页提供“从飞牛导入”：读取 `/proc/self/mounts` 以及 `/vol1`～`/vol4`、`/mnt`、`/media`、`/data` 下的“远程挂载”目录，列出阿里云盘、百度网盘、115、夸克、CloudDrive、WebDAV/CIFS/NFS 等候选。
- 导入时以 `local` 适配器接入挂载目录，FluxDrive 直接读写 fnOS 已经挂载好的路径；网盘凭证仍由 fnOS 管理，不需要在 FluxDrive 再登录一次。
- 只支持 Linux/fnOS 服务端；Windows 开发环境会明确提示不支持。`/proc/mounts` 里的 CIFS 用户名密码会脱敏，不会传到前端。
- 该方式导入的是“目录”，不会把 fnOS 内的网盘账号/Token 复制到 FluxDrive 数据库；删除 FluxDrive 记录也不会卸载 fnOS 挂载。

### 8.5 首次启动初始化向导

- 启动时先检查默认配置路径（`--config` 指定，未指定时为 `./config.toml`）：如果文件不存在，或 `[admin]` 账号密码为空、仍是默认密码 `admin`，或缺少 `server.data_dir`，则不会直接启动正式服务，而是先提供一个只包含初始化页面的轻量 HTTP 服务。
- 浏览器打开 `http://NAS_IP:19798/` 即可看到初始化页，填写**数据存储路径**、**默认挂载点**、**管理员账号**、**管理员密码**（至少 6 位，不允许 `admin`），提交后写入同一份 `config.toml`（Unix 权限 0600）。
- 写入只覆盖上述字段，手工写过的端口、WebDAV 开关、缓存等配置原样保留；现有配置解析失败时不会覆盖，直接报错退出。
- 提交完成后向导监听立即释放，同一进程内直接以新配置启动正式服务，页面轮询 `/api/healthz` 后自动跳转到登录页，无需手工重启。
- 已经配置好存储路径与管理员凭据的 `config.toml`（密码不是 `admin`）会跳过向导，直接启动；升级安装不会重复弹向导。
- 向导写入的挂载点会被视为“已完成挂载初始化”。即使数据库里还没有 `mount.configured`，只要管理员凭据已不是默认值且挂载点是绝对路径，旧版 v0.1.7 配置也会自动迁移，不再重复弹出挂载点配置框。
- 新配置默认写入 `[mount] auto_mount = true`；服务启动时若运行环境支持 FUSE，会直接挂载，否则在挂载页明确提示缺少 `/dev/fuse` 或 `fusermount`，不影响 WebDAV。
- `--init-config` 生成的配置刻意留空管理员账号密码，下一次启动即进入向导；`--check-config` 会额外打印仍待初始化的原因。

### 8.6 授权与挂载排障（v0.1.8）

- **授权成功但保存失败**：授权轮询接口在另一个轮询进行中时，会返回已取得的 token 与 `config_patch`，不再只返回 `status=ok` 让前端拿空凭证保存；前端也增加了单轮询锁，避免重叠请求触发重复创建云盘。
- **保存后掉登录**：登录会话会写入 SQLite `sessions` 表，服务升级、重启或崩溃恢复后仍然有效；只有超过 `admin.session_ttl_hours` 或主动退出才会失效。
- **升级后页面行为异常**：`index.html` 的 JS/CSS 带版本参数，静态资源改为 `no-cache`，避免浏览器继续运行旧版前端。
- **挂载点为空**：先看“挂载管理”页的 FUSE 状态。显示“运行环境不可用”时，按提示确认 `/dev/fuse`、`fusermount3` 和应用权限；需要立即访问文件可开启 WebDAV，在资源管理器映射 `http://NAS_IP:19798/dav`。
- **fnOS 提示“未找到 fusermount3/fusermount，非 root 进程无法挂载 FUSE”**：fnOS 默认没有安装 setuid 的 fusermount，普通应用用户没有 `CAP_SYS_ADMIN`，因此无法执行挂载。0.1.9 起 fnOS 包改为 `run-as: root`，直接调用 `mount(2)`，不再需要 helper；升级 `.fpk` 后在应用中心重启即可。若仍使用旧包，可 SSH 执行 `sudo apt install -y fuse3`，或把 `config/privilege` 改为 `run-as: root` 后重装。
- **阿里云盘授权成功但提示 `Forbidden / User not authorized to operate on the specified APIs you need access by oauth`**：这是阿里云盘的权限校验，不是 FluxDrive 登录问题。网页登录拿到的令牌只能在网页接口使用，调用开放平台 API 必须经过开放平台 OAuth 授权。0.1.9 起会把这条错误翻译成中文指引。可选做法：在阿里云盘开放平台注册应用并填写 `client_id`/`client_secret` 后重新授权；或者用 OpenList/alist 把阿里云盘暴露为 WebDAV，再用 FluxDrive 的 WebDAV 云盘接入。
- **能打开管理后台，但另一个地址提示“拒绝连接”**：说明该地址上没有服务在监听。检查是否用了 HTTPS 端口、端口是否被改动、fnOS 应用是否已停止；应用日志在 `$TRIM_PKGVAR/fluxdrive.log`（fnOS 应用数据目录下的 `var/fluxdrive.log`）。
- **能看到云盘目录，但里面没有文件**：v0.1.8 之前，启用加密的挂载点会把云端已有的明文文件全部隐藏，于是“选择云盘文件夹”能看到、本地挂载点却是空的。0.1.8 已兼容：历史明文文件会正常显示、读取，并支持在同一目录内重命名；通过挂载点新建的文件仍按加密写入。若仍为空，再看挂载页的 `warning`（单用户模式只对服务运行用户可见）和云盘“根目录”是否指向了空子目录。

### 8.7 扩展规范

新增云盘仅需实现 `StorageProvider` Trait 并注册至存储管理器，上层逻辑零修改：

1. 实现授权逻辑与凭证刷新
2. 完成所有 Trait 方法，统一错误类型
3. 在管理后台新增对应云盘的配置表单
4. 补充单元测试与集成测试

---

## 九、扩展能力体系

扩展能力基于核心层预留的扩展点实现，无需重构核心架构即可分阶段迭代落地。

### 9.1 媒体服务扩展

- **内置媒体库管理**：在 VFS 层之上扩展媒体元数据刮削能力，自动识别影视、音乐文件，匹配海报、简介、歌词等元信息，生成本地媒体库
- **网页播放器集成**：前端集成音视频解码播放器，支持 HDR、多音轨切换、外挂字幕挂载，浏览器端直接解码播放云端文件，无需服务端转码
- **第三方播放器对接**：生成标准播放直链，支持 PotPlayer、VLC、Infuse、nPlayer 等主流播放器直接调用，无需下载完整文件

### 9.2 离线下载扩展

- **统一离线调度中心**：支持磁力链接、BT 种子、HTTP 直链等下载任务，自动分发至支持离线下载能力的云盘执行，无需本地占用带宽
- **任务统一管控**：在 Topcoat 管理后台统一查看、暂停、取消所有云盘的离线下载任务，实时同步下载进度
- **完成自动联动**：下载完成后自动触发文件变更通知，联动媒体库自动刮削元数据，实现「提交任务 → 云端下载 → 自动入库」全链路自动化

### 9.3 多端同步扩展

- **加密云端配置同步**：云盘授权凭证、挂载配置、系统设置等数据，以用户主密码加密后同步至云端服务端
- **多设备配置共享**：同一账号登录多台 flux_drive2 设备，自动同步所有配置信息，无需在每台设备重复添加云盘、配置挂载
- **端到端加密保障**：采用端到端加密机制，服务端仅存储加密后的密文数据，无法解密用户的云盘凭证与配置信息，保障账号安全

---

## 十、部署与运行

### 10.1 编译依赖

- Linux 系统：安装 `libfuse3-dev`
- 前端资源：编译时自动通过 `rust_embed` 打包进二进制，无需额外工具
- 编译命令：`cargo build --release`
- 输出产物：单二进制可执行文件 `flux_drive2`，无额外依赖

### 10.2 典型配置文件（config.toml）

`--config` 可省略，默认读取工作目录下的 `config.toml`；文件不存在或关键项未填写时，
首次启动会先进入网页初始化向导，由向导把存储路径与管理员凭据写入同一份文件：

```
[server]
listen = "0.0.0.0"
port = 19798
data_dir = "./data"
# 允许被 fnOS / 内部管理面板 iframe 嵌入
iframe_embedding = false
# 为空且 iframe_embedding=true 时允许任意来源
frame_ancestors = []

[mount]
path = "/CloudNAS"
allow_other = true
default_uid = 0
default_gid = 0
default_dir_mode = "0755"
default_file_mode = "0644"
kernel_cache = true
max_readahead = 131072

[webdav]
# 默认关闭；在管理后台开启后会持久化到数据库
enable = false
port = 19798
path = "/dav"
enable_anonymous = false

[admin]
enable = true
port = 19798
username = "admin"
password = "your_password"

[cache]
meta_cache_size = 10000
meta_cache_ttl = 300
enable_persistent_cache = true
dir_preload = true
# 默认 10 层，可配置 1-64；超过深度按需加载
preload_depth = 10

[security]
# 默认开启；未配置 encrypt_password 时首次启动自动生成并安全保存
enabled = true
# encrypt_password = "your_strong_password"

[performance]
default_chunk_size = 4194304
max_concurrent_per_storage = 8
max_buffer_memory = 512

[[storages]]
type = "aliyundrive_open"
name = "我的阿里云盘"
refresh_token = "your_refresh_token"
# 留空则按名称拼音生成 /wodealiyunpan，重名追加 -2
# 只挂载云盘内的某个目录
root_path = "/"
# 每个挂载路径独立配置
cache_enabled = true
encrypt_enabled = true

[[storages]]
type = "pan115"
name = "我的115网盘"
# 推荐在 Web 界面点击“授权登录”，令牌自动写入
access_token = "your_access_token"
refresh_token = "your_refresh_token"
mount_path = "/pan115"
root_path = "/"
cache_enabled = true
encrypt_enabled = true
```

### 10.3 启动与访问

```
# 首次运行：无需先生成配置，直接启动后按提示在浏览器完成初始化
./flux_drive2

# 指定配置路径运行（首次同样会进入初始化向导）
./flux_drive2 --config config.toml

# 仅生成配置文件后退出（生成的配置留空管理员凭据，下次启动进入向导）
./flux_drive2 --init-config --config config.toml

# 后台守护进程运行
./flux_drive2 --config config.toml --daemon
```

- 管理后台访问：`http://NAS_IP:19798`
- 首次启动自动进入初始化向导：设置数据存储路径、默认挂载点、管理员账号与密码（至少 6 位，不能是 `admin`）；提交后写入 `config.toml` 并直接启动，无需手工重启。
- 之后使用向导里设置的账号密码登录；登录成功后会自动弹出“默认挂载点配置”，保存后持久化，后续启动直接复用。
- 默认挂载点指 FUSE 的 OS 挂载目录（缺省推荐 `/CloudNAS`）；未配置前不会自动创建、也不会自动 FUSE 挂载。
- WebDAV 默认关闭；在“设置 → WebDAV”开启后保存开关状态。访问地址：`http://NAS_IP:19798/dav`
- 添加云盘时挂载路径可留空：系统按云盘名称拼音生成主文件夹，如「阿里云盘」→ `/aliyunpan`；重名自动追加 `-2`、`-3`，用户手填冲突时会提示修改。
- 目录预加载默认 10 层（1-64 可配置），超过深度按需加载。
- 文件名与内容加密默认开启；首次启动自动生成随机 `security.encrypt_password`，保存到数据库与 `data_dir/security.encrypt_password`（Unix 0600）。关闭加密只影响后续写入/新挂载，已有加密数据仍用原密钥读取。
- 每个挂载路径独立保存 `root_path`（云盘内置根目录）、`cache_enabled`、`encrypt_enabled`；同一云盘可添加多条挂载记录。
- 阿里云盘使用官方登录页（扫码/短信/账号密码），百度网盘使用官方设备授权页（可扫码，也可在官方页用账号密码/短信），115 使用官方 OAuth 授权页（短信/账号密码，另提供 115 App 扫码）；授权成功后凭证自动回写。后台每 5 分钟检查一次，临近到期（15 分钟内）自动续期，失败会写入 `last_error` 并在云盘列表提示。
- 嵌入 iframe：在配置中开启 `server.iframe_embedding = true`，服务端会发送
  `Content-Security-Policy: frame-ancestors ...`，允许内部面板嵌入；默认关闭以防点击劫持。

### 10.4 GitHub Actions 多平台构建

`.github/workflows/release.yml` 在推送 `v*` 标签或手动触发时执行：

- Windows x86_64：`.zip`
- Linux x86_64：`.tar.gz`
- macOS Intel / Apple Silicon：`.tar.gz`（预编译包默认关闭 FUSE，避免依赖 macFUSE；WebDAV 可用）
- 飞牛 fnOS x86：`.fpk`，使用官方 `fnpack` 打包，桌面入口为 `iframe` 类型
- Release 自动附加 `SHA256SUMS`

飞牛应用模板位于 `packaging/fnos`。安装时会生成
`$TRIM_PKGETC/config.toml`（管理员账号密码留空），第一次打开应用会进入初始化向导，
设置存储路径与管理员账号密码后写回该文件；已经填写过凭据的配置不会再弹向导。

---

## 十一、工程最佳实践

### 11.1 部署与使用最佳实践

1. **路径授权最小化**：给媒体应用、下载工具等第三方应用授权目录时，仅开放对应业务子文件夹，避免授权整个云盘根目录，既提升扫描速度，也降低安全风险
2. **分片参数按需适配**：根据本地带宽与云盘特性调整分片大小与并发数，千兆带宽环境可设置为 8~~16MB 大分片，弱网环境下调至 1~~2MB 小分片，平衡速度与稳定性
3. **缓存分级配置**：对只读的媒体资源目录设置较长的元数据缓存 TTL，降低 API 调用频率；对频繁修改的工作目录设置较短 TTL，保证数据实时性
4. **权限最小化原则**：应用授权默认使用只读权限，仅在需要写入的场景单独开放写入权限，避免误操作导致云端文件丢失
5. **授权自动续期**：配置定时任务定期触发云盘授权刷新，避免 Token 过期导致挂载失效，保障服务长期稳定运行
6. **临时目录规划**：将写入临时目录设置在高速磁盘分区，提升大文件写入拼接速度；确保临时目录所在磁盘有足够剩余空间，避免写入失败

### 11.2 开发与维护最佳实践

1. **新增云盘遵循 Trait 规范**：扩展新云盘时严格实现 `StorageProvider` 所有接口，统一错误类型，保证上层逻辑无需修改即可兼容
2. **核心逻辑单测覆盖**：VFS 核心调度、读写调度、加密算法等核心模块保证单元测试覆盖率，避免迭代引入回归问题
3. **配置向后兼容**：配置字段新增时设置默认值，保证旧版本配置文件可正常加载，升级版本无需手动修改配置
4. **日志分级输出**：生产环境默认输出 Info 级别日志，排查问题时临时开启 Debug 级别，避免日志量过大占用磁盘空间
5. **数据库版本化管理**：所有表结构变更通过 migrations 脚本管理，支持版本升级自动执行 schema 变更，无需手动修改数据库

### 11.3 性能调优最佳实践

1. **内核参数调优**：Linux 环境下调整 FUSE 相关内核参数，增大 max_readahead 预读窗口，开启内核缓存，提升重复读取性能
2. **并发数合理设置**：单云盘并发数不宜过高，避免触发云盘风控限速，建议默认 4~8 并发，根据实际情况逐步调整
3. **内存阈值管控**：根据设备总内存合理设置读写缓冲区最大内存占用，避免大文件读写耗尽系统内存，影响其他服务运行
4. **定期清理缓存**：长期运行场景下，可配置定期清理过期的持久化元数据缓存，避免数据库文件持续膨胀
