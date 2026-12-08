# FluxDrive fnOS 应用包

这是 FluxDrive 的飞牛 fnOS 原生应用模板，GitHub Actions 会把 Linux x86_64 二进制放入
`app/server/flux_drive2`，再用官方 `fnpack` 打包为 `.fpk`。

## 安装后目录

- 配置：`$TRIM_PKGETC/config.toml`
- 数据：`$TRIM_PKGVAR/data`
- 日志：`$TRIM_PKGVAR/fluxdrive.log`
- 应用入口：`app/ui/config` 中声明为 `iframe`，桌面窗口直接嵌入管理后台。

## 首次使用

安装脚本会从 `app/server/config.template.toml` 生成配置；首次打开应用会进入初始化向导，
由向导设置管理员账号密码（至少 6 位，不能是 `admin`）并写回 `$TRIM_PKGETC/config.toml`。
之后若要改密码，直接编辑该文件的 `[admin]` 段，再在应用中心重启 FluxDrive。

启动命令必须显式指定配置：

```bash
flux_drive2 --config "$TRIM_PKGETC/config.toml"
```

桌面入口声明为 `iframe`，配置模板默认开启 `iframe_embedding = true`。
如果通过 HTTPS 域名访问 fnOS，浏览器会阻止 HTTPS 页面嵌入 `http://NAS:19798`；
此时请在 fnOS/Nginx 层为 FluxDrive 增加 HTTPS 反向代理，并把 `ui/config`
中的 `protocol`/`port` 改为代理入口，或直接使用直连 HTTP 地址访问。

## FUSE 挂载

- 应用包声明 `run-as: root`。fnOS 默认不安装 `fusermount3`，普通用户进程没有 `CAP_SYS_ADMIN`，无法执行 `mount(2)`；以 root 运行时可以直接挂载 FUSE，不需要 setuid helper。
- 文件管理器用其它用户访问挂载目录，FUSE 仍需 `allow_other`。启动脚本以 root 执行时会幂等检查 `/etc/fuse.conf`，缺少 `user_allow_other` 时自动追加；升级后重启应用即可生效。
- 运行环境仍需要 `/dev/fuse`；缺少时启动脚本会尝试 `modprobe fuse`，仍失败则在挂载页显示具体原因，不影响 WebDAV。
- 如果你更希望应用以普通用户运行，请在 `config/privilege` 改回 `run-as: package`，并在系统里安装 fuse3（`apt install -y fuse3`），否则挂载会报“未找到 fusermount3/fusermount”。

## 本地打包

```bash
# 先构建 Linux 目标
cargo build --release --target x86_64-unknown-linux-gnu

# 准备 staging（示例）
cp target/x86_64-unknown-linux-gnu/release/flux_drive2 packaging/fnos/app/server/
chmod +x packaging/fnos/cmd/* packaging/fnos/app/server/flux_drive2
fnpack build --directory packaging/fnos --nosign
```

`--nosign` 适合内测/自用；上架飞牛应用中心需要按官方文档配置开发者证书后去掉该参数。
