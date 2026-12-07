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
`admin` / `admin`。请通过 SSH 或文件管理修改 `$TRIM_PKGETC/config.toml`
中的 `admin.password`，然后在应用中心重启 FluxDrive。

启动命令必须显式指定配置：

```bash
flux_drive2 --config "$TRIM_PKGETC/config.toml"
```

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
