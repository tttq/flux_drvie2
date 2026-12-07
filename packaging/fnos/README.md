# FluxDrive fnOS 应用包

这是 FluxDrive 的飞牛 fnOS 原生应用模板，GitHub Actions 会把 Linux x86_64 二进制放入
`app/server/flux_drive2`，再用官方 `fnpack` 打包为 `.fpk`。

## 安装后目录

- 配置：`$TRIM_PKGETC/config.toml`
- 数据：`$TRIM_PKGVAR/data`
- 日志：`$TRIM_PKGVAR/fluxdrive.log`
- 应用入口：`app/ui/config` 中声明为 `iframe`，桌面窗口直接嵌入管理后台。

## 首次使用

安装脚本会从 `app/server/config.template.toml` 生成配置，默认账号为
`admin` / `admin`，并把配置/数据目录的属主交给 `run-as=package` 的应用用户。
请通过 SSH 或文件管理修改 `$TRIM_PKGETC/config.toml` 中的 `admin.password`，
然后在应用中心重启 FluxDrive。

启动命令必须显式指定配置：

```bash
flux_drive2 --config "$TRIM_PKGETC/config.toml"
```

桌面入口声明为 `iframe`，配置模板默认开启 `iframe_embedding = true`。
如果通过 HTTPS 域名访问 fnOS，浏览器会阻止 HTTPS 页面嵌入 `http://NAS:19798`；
此时请在 fnOS/Nginx 层为 FluxDrive 增加 HTTPS 反向代理，并把 `ui/config`
中的 `protocol`/`port` 改为代理入口，或直接使用直连 HTTP 地址访问。

## FUSE 挂载

- fnOS 文件管理器通过其它用户访问挂载目录，FUSE 必须启用 `allow_other`。启动脚本会在以 root 执行时幂等检查 `/etc/fuse.conf`，缺少 `user_allow_other` 时自动追加；升级后重启应用即可生效。
- 如果安装/启动脚本不是以 root 执行，无法修改 `/etc/fuse.conf`，应用会退回单用户挂载；管理后台“挂载管理”页会显示“已挂载（仅服务用户）”警告，此时仅 FluxDrive 运行用户能看到内容。可手动执行：
  ```bash
  echo user_allow_other | sudo tee -a /etc/fuse.conf
  ```
  然后重新挂载。
- 运行环境仍需要 `/dev/fuse` 和 `fusermount3`/`fusermount`；缺少时挂载页会显示具体原因，不影响 WebDAV。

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
