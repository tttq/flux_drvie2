//! 内置的公开客户端身份（Web / 设备码授权用）。
//!
//! 这些值来自各网盘官方 Web 客户端或长期公开的开源客户端，用于完成
//! “用户网页登录/扫码/设备码授权 → 服务端换 token”的流程；它们不是 FluxDrive
//! 在开放平台申请到的私有应用密钥，也不需要用户自行登记。
//!
//! 这样做的目的是对齐飞牛 fnOS 远程挂载的体验：用户只看到“授权登录”，
//! 不需要填写 `client_id` / `client_secret` / `redirect_uri`。
//! 如果某天官方收紧公开客户端身份，运维仍可通过环境变量覆盖，而不必改代码。

/// 阿里云盘网页版的公开 OAuth 客户端 ID（登录页与二维码流程共用）。
pub const ALIYUN_WEB_CLIENT_ID: &str = "25dzX3vbYqktVxyX";

/// 百度网盘设备码授权使用的公开应用身份（bypy 等客户端长期使用）。
pub const BAIDU_DEVICE_APP_KEY: &str = "q8WE4EpCsau1oS0MplgMKNBn";
pub const BAIDU_DEVICE_SECRET_KEY: &str = "PA4MhwB5RE7DacKtoP2i8ikCnNzAqYTD";

/// 115 开放平台设备码授权使用的公开 AppID（p115client 默认值）。
pub const PAN115_DEVICE_APP_ID: &str = "100195125";

/// OpenList 社区维护的阿里云盘在线 API 中转（与 OpenList 的“在线 API”一致）：
/// 用官方网页登录得到的 refresh_token 换回开放平台可用的 access_token。
/// 不掌握开放平台 client_secret 时，这是避免让用户登记应用参数的可行路径。
/// 默认使用 OpenList 官方文档给出的公益地址，可用环境变量替换为自建服务。
pub const ALIYUN_TOKEN_PROXY: &str = "https://api.oplist.org/alicloud/renewapi";

fn env_or(default: &str, key: &str) -> String {
    std::env::var(key)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| default.to_string())
}

pub fn aliyun_web_client_id() -> String {
    env_or(ALIYUN_WEB_CLIENT_ID, "FLUXDRIVE_ALIYUN_WEB_CLIENT_ID")
}

pub fn baidu_device_app_key() -> String {
    env_or(BAIDU_DEVICE_APP_KEY, "FLUXDRIVE_BAIDU_APP_KEY")
}

pub fn baidu_device_secret_key() -> String {
    env_or(BAIDU_DEVICE_SECRET_KEY, "FLUXDRIVE_BAIDU_SECRET_KEY")
}

pub fn pan115_device_app_id() -> String {
    env_or(PAN115_DEVICE_APP_ID, "FLUXDRIVE_115_APP_ID")
}

pub fn aliyun_token_proxy() -> String {
    env_or(ALIYUN_TOKEN_PROXY, "FLUXDRIVE_ALIYUN_TOKEN_PROXY")
}
