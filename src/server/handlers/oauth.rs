//! 飞牛式网页/扫码授权：用户只看到“授权登录”，不再填写开放平台应用参数。
//!
//! - 阿里云盘：内嵌官方登录页（扫码、短信、账号密码三种方式都可用），
//!   登录页通过 postMessage 回传令牌；也保留二维码接口作为兜底；
//! - 百度网盘：官方设备授权页（可扫码，也可在官方页用账号密码/短信）；
//! - 115 网盘：官方 OAuth 授权页（短信/账号密码），回调页用授权码换 token；
//!   115 页面会做 frame-busting，因此只能放在独立窗口而不是 iframe。
//!
//! 所有临时会话只保存在内存，重启后需要重新授权；授权成功后凭证会
//! 自动写回已有云盘，或返回给前端随新云盘一起保存。

use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::storage::{builtin_apps, pan115_auth};
use axum::extract::{Query, State};
use axum::http::{header, HeaderMap};
use axum::Json;
use base64::{
    engine::general_purpose::{STANDARD, URL_SAFE, URL_SAFE_NO_PAD},
    Engine as _,
};
use qrcode::render::svg;
use qrcode::QrCode;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

const ALIYUN_QR_GENERATE: &str = "https://passport.aliyundrive.com/newlogin/qrcode/generate.do";
const ALIYUN_QR_QUERY: &str = "https://passport.aliyundrive.com/newlogin/qrcode/query.do";
const ALIYUN_TOKEN_LOGIN: &str = "https://auth.aliyundrive.com/v2/oauth/token_login";
const ALIYUN_TOKEN_GET: &str = "https://api.aliyundrive.com/token/get";
const ALIYUN_WEB_LOGIN: &str = "https://passport.aliyundrive.com/mini_login.htm?lang=zh_cn&appName=aliyun_drive&appEntrance=web&styleType=vertical&bizParams=&notLoadSsoView=false&notKeepLogin=false&isMobile=false";
const BAIDU_DEVICE_CODE: &str = "https://openapi.baidu.com/oauth/2.0/device/code";
const BAIDU_TOKEN: &str = "https://openapi.baidu.com/oauth/2.0/token";

#[derive(Clone)]
enum AuthFlow {
    /// 官方登录页 iframe 流程：登录结果由 `/oauth/complete` 回写。
    AliyunWeb,
    AliyunQr {
        t: i64,
        ck: String,
    },
    BaiduDevice {
        device_code: String,
        interval: u64,
        expires_at: Instant,
        last_poll: Instant,
    },
    /// 115 官方 OAuth 授权页：账号密码/短信验证码登录后回跳本地 callback。
    Pan115Web {
        verifier: String,
        redirect_uri: String,
    },
}

#[derive(Clone)]
pub struct PendingAuth {
    provider: String,
    storage_id: Option<String>,
    flow: AuthFlow,
    status: String,
    result: Option<Value>,
    error: Option<String>,
    /// 已有云盘是否已经在本次会话中写回凭证，避免重复刷新。
    applied: bool,
    created_at: Instant,
    polling: bool,
}

pub type OAuthPending = std::sync::Arc<Mutex<HashMap<String, PendingAuth>>>;

#[derive(Debug, Deserialize)]
pub struct StartInput {
    pub provider: String,
    /// 编辑已有云盘时传入，授权成功后直接写入该云盘配置。
    pub storage_id: Option<String>,
    /// `web`（默认，官方登录页）或 `qrcode`（二维码兜底）。
    #[serde(default)]
    pub mode: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ResultQuery {
    pub state: String,
}

#[derive(Debug, Deserialize)]
pub struct CompleteInput {
    pub state: String,
    pub token: Value,
}

#[derive(Debug, Deserialize)]
pub struct Complete115Input {
    pub state: String,
    pub code: String,
}

fn normalize_provider(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "aliyundrive_open" | "aliyundrive" | "aliyun" | "ali" => Some("aliyundrive_open"),
        "baidupan" | "baidu" | "baidupan_open" => Some("baidupan"),
        "pan115" | "115" | "115pan" | "115drive" => Some("pan115"),
        _ => None,
    }
}

fn qr_svg(content: &str) -> Result<String, String> {
    let code = QrCode::new(content.as_bytes()).map_err(|err| format!("生成二维码失败: {err}"))?;
    Ok(code
        .render::<svg::Color>()
        .min_dimensions(220, 220)
        .dark_color(svg::Color("#111827"))
        .light_color(svg::Color("#ffffff"))
        .build())
}

fn user_agent() -> String {
    "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/122.0 Safari/537.36".into()
}

/// 发起授权。返回二维码/设备码，不返回任何需要用户填写的应用参数。
pub async fn start(
    State(state): State<ServerState>,
    _auth: AuthUser,
    headers: HeaderMap,
    Json(input): Json<StartInput>,
) -> ApiResult<Value> {
    let provider = normalize_provider(&input.provider).ok_or_else(|| {
        crate::utils::error::FluxError::Invalid("该网盘暂不支持网页授权，请使用扫码授权".into())
    })?;
    let storage_id = if let Some(id) = input.storage_id.as_deref() {
        let record = state
            .storages
            .record(id)
            .ok_or_else(|| crate::utils::error::FluxError::NotFound(format!("云盘不存在: {id}")))?;
        if normalize_provider(&record.provider) != Some(provider) {
            return Err(crate::utils::error::FluxError::Invalid(
                "授权类型与已有云盘类型不一致".into(),
            )
            .into());
        }
        Some(id.to_string())
    } else {
        None
    };

    let session_id = uuid::Uuid::new_v4().to_string();
    let mode = input
        .mode
        .as_deref()
        .unwrap_or("web")
        .trim()
        .to_ascii_lowercase();
    let (flow, payload) = if provider == "aliyundrive_open" {
        if mode == "qrcode" {
            start_aliyun(&state, &session_id).await?
        } else if mode == "web" {
            start_aliyun_web(&session_id)
        } else {
            return Err(crate::utils::error::FluxError::Invalid(
                "不支持的授权模式，可选 web 或 qrcode".into(),
            )
            .into());
        }
    } else {
        if provider == "pan115" {
            start_115_web(&state, &session_id, &headers)
        } else {
            start_baidu(&state, &session_id).await?
        }
    };

    let now = Instant::now();
    let mut pending = state.oauth_pending.lock().expect("oauth pending poisoned");
    pending.retain(|_, item| item.created_at.elapsed() < Duration::from_secs(15 * 60));
    pending.insert(
        session_id.clone(),
        PendingAuth {
            provider: provider.to_string(),
            storage_id,
            flow,
            status: "waiting".into(),
            result: None,
            error: None,
            applied: false,
            created_at: now,
            polling: false,
        },
    );
    drop(pending);

    let mut payload = payload;
    payload["provider"] = json!(provider);
    payload["state"] = json!(session_id);
    ok(payload)
}

fn start_aliyun_web(session_id: &str) -> (AuthFlow, Value) {
    (
        AuthFlow::AliyunWeb,
        json!({
            "flow": "web_login",
            "auth_url": format!("/auth/aliyun.html?state={session_id}&embed=1"),
            "web_url": ALIYUN_WEB_LOGIN,
            "expires_in": 600,
            "poll_interval": 2,
            "login_methods": ["qrcode", "sms", "password"],
            "message": "请在官方登录页使用扫码、短信验证码或账号密码登录",
        }),
    )
}

fn start_115_web(state: &ServerState, session_id: &str, headers: &HeaderMap) -> (AuthFlow, Value) {
    let origin = state
        .cfg
        .server
        .public_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(|value| value.trim_end_matches('/').to_string())
        .or_else(|| {
            headers
                .get(header::ORIGIN)
                .and_then(|value| value.to_str().ok())
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(|value| value.trim_end_matches('/').to_string())
        })
        .unwrap_or_else(|| format!("http://127.0.0.1:{}", state.cfg.server.port));
    let redirect_uri = format!("{origin}/auth/115-callback.html");
    let pkce = pan115_auth::generate_pkce();
    let mut auth_url = url::Url::parse("https://qrcodeapi.115.com/open/authorize")
        .expect("115 authorize URL is static");
    auth_url
        .query_pairs_mut()
        .append_pair("client_id", &builtin_apps::pan115_device_app_id())
        .append_pair("redirect_uri", &redirect_uri)
        .append_pair("response_type", "code")
        .append_pair("state", session_id)
        .append_pair("code_challenge", &pkce.challenge)
        .append_pair("code_challenge_method", "sha256");
    (
        AuthFlow::Pan115Web {
            verifier: pkce.verifier,
            redirect_uri,
        },
        json!({
            "flow": "web_login",
            "auth_url": auth_url.to_string(),
            "web_url": auth_url.to_string(),
            "presentation": "popup",
            "expires_in": 600,
            "poll_interval": 2,
            "login_methods": ["qrcode", "sms", "password"],
            "message": "请在 115 官方授权页使用短信验证码或账号密码登录；扫码请使用 115 App",
        }),
    )
}

/// 官方登录页通过 postMessage 拿到 token 后回写到这里。
pub async fn complete(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Json(input): Json<CompleteInput>,
) -> ApiResult<Value> {
    let token = normalize_aliyun_login_token(&input.token)?;
    let mut pending = state.oauth_pending.lock().expect("oauth pending poisoned");
    let Some(item) = pending.get_mut(&input.state) else {
        return Err(
            crate::utils::error::FluxError::NotFound("授权会话不存在或已过期".into()).into(),
        );
    };
    if item.provider != "aliyundrive_open" {
        return Err(
            crate::utils::error::FluxError::Invalid("该授权会话不是阿里云盘类型".into()).into(),
        );
    }
    if item.created_at.elapsed() > Duration::from_secs(15 * 60) {
        return Err(
            crate::utils::error::FluxError::NotFound("授权会话已过期，请重新发起".into()).into(),
        );
    }
    item.status = "ok".into();
    item.result = Some(token);
    item.error = None;
    ok(json!({ "status": "ok" }))
}

/// 115 官方授权页回跳后，用一次性 code + 服务端保存的 PKCE verifier 换 token。
pub async fn complete_115(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Json(input): Json<Complete115Input>,
) -> ApiResult<Value> {
    let (verifier, redirect_uri) = {
        let pending = state.oauth_pending.lock().expect("oauth pending poisoned");
        let Some(item) = pending.get(&input.state) else {
            return Err(
                crate::utils::error::FluxError::NotFound("授权会话不存在或已过期".into()).into(),
            );
        };
        if item.provider != "pan115" {
            return Err(crate::utils::error::FluxError::Invalid(
                "该授权会话不是 115 网盘类型".into(),
            )
            .into());
        }
        if item.created_at.elapsed() > Duration::from_secs(15 * 60) {
            return Err(crate::utils::error::FluxError::NotFound(
                "授权会话已过期，请重新发起".into(),
            )
            .into());
        }
        match &item.flow {
            AuthFlow::Pan115Web {
                verifier,
                redirect_uri,
            } => (verifier.clone(), redirect_uri.clone()),
            _ => {
                return Err(crate::utils::error::FluxError::Invalid(
                    "该授权会话不是 115 网页授权流程".into(),
                )
                .into())
            }
        }
    };

    let token = match pan115_auth::exchange_code(
        state.storages.http(),
        &builtin_apps::pan115_device_app_id(),
        &input.code,
        &verifier,
        &redirect_uri,
    )
    .await
    {
        Ok(token) => token,
        Err(err) => {
            let message = format!("115 授权失败: {err}");
            if let Ok(mut pending) = state.oauth_pending.lock() {
                if let Some(item) = pending.get_mut(&input.state) {
                    item.status = "error".into();
                    item.error = Some(message.clone());
                }
            }
            return Err(crate::utils::error::FluxError::Internal(message).into());
        }
    };

    let mut pending = state.oauth_pending.lock().expect("oauth pending poisoned");
    let Some(item) = pending.get_mut(&input.state) else {
        return Err(
            crate::utils::error::FluxError::NotFound("授权会话不存在或已过期".into()).into(),
        );
    };
    item.status = "ok".into();
    item.result = Some(token);
    item.error = None;
    ok(json!({ "status": "ok" }))
}

fn normalize_aliyun_login_token(token: &Value) -> Result<Value, crate::utils::error::FluxError> {
    // 官方登录页在不同入口下会把登录结果放在 bizExt（base64 JSON）里，
    // 而不是直接给 accessToken/refreshToken；这里统一解开再取字段。
    let mut source = token.clone();
    if pick_string(&source, &["refresh_token", "refreshToken"]).is_none() {
        if let Some(raw) = pick_string(&source, &["bizExt", "biz_ext"]) {
            source = parse_aliyun_biz(&json!({ "bizExt": raw }))
                .map_err(crate::utils::error::FluxError::Invalid)?;
        }
    }
    let access = pick_string(&source, &["access_token", "accessToken"]).unwrap_or_default();
    let refresh = pick_string(&source, &["refresh_token", "refreshToken"]).unwrap_or_default();
    if refresh.is_empty() {
        return Err(crate::utils::error::FluxError::Invalid(
            "阿里云盘登录结果缺少 refreshToken".into(),
        ));
    }
    Ok(json!({
        "access_token": access,
        "refresh_token": refresh,
        "expires_in": pick_u64(&source, &["expires_in", "expiresIn"]).unwrap_or(7200),
        "user_id": pick_string(&source, &["user_id", "userId"]).unwrap_or_default(),
        "nick_name": pick_string(&source, &["nick_name", "nickName"]).unwrap_or_default(),
        "default_drive_id": pick_string(&source, &["default_drive_id", "defaultDriveId"]).unwrap_or_default(),
    }))
}

fn pick_string(value: &Value, keys: &[&str]) -> Option<String> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(Value::as_str)
            .filter(|item| !item.is_empty())
            .map(str::to_string)
    })
}

fn pick_u64(value: &Value, keys: &[&str]) -> Option<u64> {
    keys.iter().find_map(|key| {
        value
            .get(*key)
            .and_then(|item| item.as_u64().or_else(|| item.as_str()?.parse().ok()))
    })
}

async fn start_aliyun(
    state: &ServerState,
    _session_id: &str,
) -> std::result::Result<(AuthFlow, Value), crate::utils::error::FluxError> {
    let client = state.storages.http().raw();
    let resp = client
        .get(ALIYUN_QR_GENERATE)
        .query(&[
            ("appName", "aliyun_drive"),
            ("fromSite", "52"),
            ("appEntrance", "web"),
            ("isMobile", "false"),
            ("lang", "zh_CN"),
            ("returnUrl", ""),
            ("bizParams", ""),
            ("_bx-v", "2.0.31"),
        ])
        .header(reqwest::header::USER_AGENT, user_agent())
        .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
        .header(reqwest::header::REFERER, "https://www.aliyundrive.com/")
        .send()
        .await
        .map_err(|err| {
            crate::utils::error::FluxError::Internal(format!("阿里云盘二维码请求失败: {err}"))
        })?;
    let status = resp.status();
    let payload: Value = resp.json().await.map_err(|err| {
        crate::utils::error::FluxError::Internal(format!("阿里云盘二维码响应无效: {err}"))
    })?;
    if !status.is_success()
        || payload.pointer("/content/success").and_then(Value::as_bool) == Some(false)
    {
        return Err(crate::utils::error::FluxError::Internal(format!(
            "阿里云盘二维码获取失败: {payload}"
        )));
    }
    let data = payload.pointer("/content/data").ok_or_else(|| {
        crate::utils::error::FluxError::Internal("阿里云盘二维码响应缺少 data".into())
    })?;
    let t = data
        .get("t")
        .and_then(Value::as_i64)
        .ok_or_else(|| crate::utils::error::FluxError::Internal("阿里云盘二维码缺少 t".into()))?;
    let ck = data
        .get("ck")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crate::utils::error::FluxError::Internal("阿里云盘二维码缺少 ck".into()))?
        .to_string();
    let qr_content = data
        .get("codeContent")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| crate::utils::error::FluxError::Internal("阿里云盘二维码内容为空".into()))?
        .to_string();
    let svg = qr_svg(&qr_content).map_err(crate::utils::error::FluxError::Internal)?;

    Ok((
        AuthFlow::AliyunQr { t, ck },
        json!({
            "flow": "qrcode",
            "qr_svg": svg,
            "qr_content": qr_content,
            "web_url": qr_content,
            "expires_in": 300,
            "poll_interval": 2,
            "message": "请使用阿里云盘 App 扫码，并在手机上确认登录",
        }),
    ))
}

async fn start_baidu(
    state: &ServerState,
    _session_id: &str,
) -> std::result::Result<(AuthFlow, Value), crate::utils::error::FluxError> {
    let client_id = builtin_apps::baidu_device_app_key();
    let resp = state
        .storages
        .http()
        .raw()
        .get(BAIDU_DEVICE_CODE)
        .query(&[
            ("client_id", client_id.as_str()),
            ("response_type", "device_code"),
            ("scope", "basic,netdisk"),
        ])
        .header(reqwest::header::USER_AGENT, user_agent())
        .send()
        .await
        .map_err(|err| {
            crate::utils::error::FluxError::Internal(format!("百度设备码请求失败: {err}"))
        })?;
    let status = resp.status();
    let payload: Value = resp.json().await.map_err(|err| {
        crate::utils::error::FluxError::Internal(format!("百度设备码响应无效: {err}"))
    })?;
    if !status.is_success() {
        return Err(crate::utils::error::FluxError::Internal(format!(
            "百度设备码获取失败: {payload}"
        )));
    }
    let device_code = payload
        .get("device_code")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| {
            crate::utils::error::FluxError::Internal("百度设备码响应缺少 device_code".into())
        })?
        .to_string();
    let user_code = payload
        .get("user_code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let verification_url = payload
        .get("verification_url")
        .and_then(Value::as_str)
        .unwrap_or("https://openapi.baidu.com/device")
        .to_string();
    let qr_image_url = payload
        .get("qrcode_url")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    let expires_in = payload
        .get("expires_in")
        .and_then(Value::as_u64)
        .unwrap_or(300)
        .clamp(60, 1800);
    let interval = payload
        .get("interval")
        .and_then(Value::as_u64)
        .unwrap_or(5)
        .clamp(2, 30);

    let login_url = {
        let mut url = url::Url::parse(&verification_url).map_err(|err| {
            crate::utils::error::FluxError::Internal(format!("百度授权页地址无效: {err}"))
        })?;
        if !user_code.is_empty() {
            url.query_pairs_mut().append_pair("code", &user_code);
        }
        url.to_string()
    };

    Ok((
        AuthFlow::BaiduDevice {
            device_code,
            interval,
            expires_at: Instant::now() + Duration::from_secs(expires_in),
            last_poll: Instant::now() - Duration::from_secs(interval),
        },
        json!({
            "flow": "device_code",
            "verification_url": verification_url,
            "auth_url": login_url,
            "user_code": user_code,
            "qr_image_url": qr_image_url,
            "login_methods": ["qrcode", "sms", "password"],
            "expires_in": expires_in,
            "poll_interval": interval,
            "message": "可扫码，或在下方官方页面用短信验证码/账号密码登录",
        }),
    ))
}

/// 轮询授权状态；成功后返回 token（已有云盘会先自动写回）。
pub async fn result(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<ResultQuery>,
) -> ApiResult<Value> {
    let snapshot = {
        let mut pending = state.oauth_pending.lock().expect("oauth pending poisoned");
        let Some(item) = pending.get_mut(&query.state) else {
            return Err(
                crate::utils::error::FluxError::NotFound("授权会话不存在或已过期".into()).into(),
            );
        };
        if item.created_at.elapsed() > Duration::from_secs(15 * 60) {
            return Err(crate::utils::error::FluxError::NotFound(
                "授权会话已过期，请重新发起".into(),
            )
            .into());
        }
        if item.polling {
            // 另一个轮询正在请求官方接口：不能只返回 status=ok 而不带 token，
            // 否则前端会以为授权成功、拿空凭证去保存，出现“授权成功但保存失败”。
            let patch = item
                .result
                .as_ref()
                .map(|token| credential_patch(&item.provider, token));
            return ok(json!({
                "status": item.status.clone(),
                "polling": true,
                "token": item.result.clone(),
                "saved": item.applied,
                "config_patch": patch,
            }));
        }
        item.polling = true;
        (
            item.provider.clone(),
            item.flow.clone(),
            item.storage_id.clone(),
            item.status.clone(),
            item.result.clone(),
            item.error.clone(),
            item.applied,
        )
    };

    if let Some(error) = snapshot.5 {
        finish_poll(&state, &query.state);
        return ok(json!({ "status": "error", "message": error }));
    }
    if let Some(token) = snapshot.4 {
        let mut saved = snapshot.6;
        let mut save_error = None;
        if !saved {
            if let Some(storage_id) = snapshot.2.as_deref() {
                let patch = credential_patch(&snapshot.0, &token);
                match state
                    .storages
                    .apply_credentials(&state.db, storage_id, patch)
                    .await
                {
                    Ok(_) => {
                        saved = true;
                        mark_applied(&state, &query.state);
                    }
                    Err(err) => {
                        save_error = Some(format!("授权成功，但保存凭证失败: {err}"));
                    }
                }
            }
        }
        finish_poll(&state, &query.state);
        if let Some(message) = save_error {
            return ok(json!({
                "status": "error",
                "message": message,
                "token": token,
                "config_patch": credential_patch(&snapshot.0, &token),
            }));
        }
        return ok(json!({
            "status": "ok",
            "token": token,
            "saved": saved,
            "config_patch": credential_patch(&snapshot.0, &token),
        }));
    }

    let outcome = poll_flow(&state, &snapshot.0, &snapshot.1).await;
    let mut saved = false;
    let mut save_error = None;
    let mut token = None;
    let next_status;
    let mut error = None;

    match outcome {
        Ok(PollOutcome::Pending(status)) => next_status = status,
        Ok(PollOutcome::Scanned) => next_status = "scanned".into(),
        Ok(PollOutcome::Token(value)) => {
            next_status = "ok".into();
            if let Some(storage_id) = snapshot.2.as_deref() {
                let patch = credential_patch(&snapshot.0, &value);
                match state
                    .storages
                    .apply_credentials(&state.db, storage_id, patch)
                    .await
                {
                    Ok(_) => saved = true,
                    Err(err) => {
                        save_error = Some(format!("授权成功，但保存凭证失败: {err}"));
                    }
                }
            }
            token = Some(value);
        }
        Err(message) => {
            next_status = "error".into();
            error = Some(message);
        }
    }

    // 官方登录页可能在本次 poll 进行期间通过 `/oauth/complete` 写入了结果。
    // 这时不能被上面仍然为 waiting 的 poll 结果覆盖，否则主界面会一直等待。
    let completed = {
        let mut pending = state.oauth_pending.lock().expect("oauth pending poisoned");
        let Some(item) = pending.get_mut(&query.state) else {
            return Err(
                crate::utils::error::FluxError::NotFound("授权会话不存在或已过期".into()).into(),
            );
        };
        item.polling = false;
        if item.result.is_some() {
            Some((item.result.clone().unwrap(), item.applied))
        } else {
            item.status = next_status.clone();
            item.result = token.clone();
            item.error = error.clone();
            item.applied = saved;
            None
        }
    };

    if let Some((value, already_saved)) = completed {
        let mut saved = already_saved;
        let mut save_error = None;
        if !saved {
            if let Some(storage_id) = snapshot.2.as_deref() {
                let patch = credential_patch(&snapshot.0, &value);
                match state
                    .storages
                    .apply_credentials(&state.db, storage_id, patch)
                    .await
                {
                    Ok(_) => {
                        saved = true;
                        mark_applied(&state, &query.state);
                    }
                    Err(err) => {
                        save_error = Some(format!("授权成功，但保存凭证失败: {err}"));
                    }
                }
            }
        }
        if let Some(message) = save_error {
            return ok(json!({
                "status": "error",
                "message": message,
                "token": value,
                "config_patch": credential_patch(&snapshot.0, &value),
            }));
        }
        return ok(json!({
            "status": "ok",
            "token": value,
            "saved": saved,
            "config_patch": credential_patch(&snapshot.0, &value),
        }));
    }

    if let Some(message) = save_error {
        return ok(json!({ "status": "error", "message": message, "token": token }));
    }
    if let Some(message) = error {
        return ok(json!({ "status": "error", "message": message }));
    }
    if let Some(value) = token {
        return ok(json!({
            "status": "ok",
            "token": value,
            "saved": saved,
            "config_patch": credential_patch(&snapshot.0, &value),
        }));
    }
    ok(json!({ "status": next_status }))
}

fn finish_poll(state: &ServerState, session: &str) {
    if let Some(item) = state
        .oauth_pending
        .lock()
        .expect("oauth pending poisoned")
        .get_mut(session)
    {
        item.polling = false;
    }
}

fn mark_applied(state: &ServerState, session: &str) {
    if let Some(item) = state
        .oauth_pending
        .lock()
        .expect("oauth pending poisoned")
        .get_mut(session)
    {
        item.applied = true;
    }
}

enum PollOutcome {
    Pending(String),
    Scanned,
    Token(Value),
}

async fn poll_flow(
    state: &ServerState,
    provider: &str,
    flow: &AuthFlow,
) -> Result<PollOutcome, String> {
    match (provider, flow) {
        ("aliyundrive_open", AuthFlow::AliyunWeb) => Ok(PollOutcome::Pending("waiting".into())),
        ("aliyundrive_open", AuthFlow::AliyunQr { t, ck, .. }) => poll_aliyun(state, *t, ck).await,
        ("baidupan", AuthFlow::BaiduDevice { .. }) => poll_baidu(state, flow).await,
        ("pan115", AuthFlow::Pan115Web { .. }) => Ok(PollOutcome::Pending("waiting".into())),
        _ => Err("授权会话类型不匹配，请重新发起".into()),
    }
}

async fn poll_aliyun(state: &ServerState, t: i64, ck: &str) -> Result<PollOutcome, String> {
    let resp = state
        .storages
        .http()
        .raw()
        .post(ALIYUN_QR_QUERY)
        .query(&[
            ("appName", "aliyun_drive"),
            ("fromSite", "52"),
            ("_bx-v", "2.0.31"),
        ])
        .form(&[
            ("t", t.to_string()),
            ("ck", ck.to_string()),
            ("appName", "aliyun_drive".into()),
            ("appEntrance", "web".into()),
            ("isMobile", "false".into()),
            ("lang", "zh_CN".into()),
            ("returnUrl", String::new()),
            ("fromSite", "52".into()),
            ("bizParams", String::new()),
            ("navlanguage", "zh-CN".into()),
            ("navPlatform", "MacIntel".into()),
        ])
        .header(reqwest::header::USER_AGENT, user_agent())
        .header(reqwest::header::ACCEPT, "application/json, text/plain, */*")
        .header(reqwest::header::REFERER, "https://www.aliyundrive.com/")
        .send()
        .await
        .map_err(|err| format!("阿里云盘扫码状态查询失败: {err}"))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|err| format!("阿里云盘扫码状态响应无效: {err}"))?;
    if !status.is_success() {
        return Err(format!("阿里云盘扫码状态查询失败: {payload}"));
    }
    let data = payload
        .pointer("/content/data")
        .ok_or_else(|| format!("阿里云盘扫码状态响应缺少 data: {payload}"))?;
    let qr_status = data
        .get("qrCodeStatus")
        .and_then(Value::as_str)
        .unwrap_or("NEW");
    match qr_status {
        "NEW" => Ok(PollOutcome::Pending("waiting".into())),
        "SCANED" => Ok(PollOutcome::Scanned),
        "EXPIRED" => Err("二维码已过期，请重新发起授权".into()),
        "CANCELED" => Err("已在手机上取消登录".into()),
        "CONFIRMED" => {
            let login = parse_aliyun_biz(data)?;
            let access = login
                .get("accessToken")
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .ok_or_else(|| "阿里云盘登录结果缺少 accessToken".to_string())?;
            let token = exchange_aliyun(state, access, &login).await?;
            Ok(PollOutcome::Token(token))
        }
        other => Ok(PollOutcome::Pending(format!("waiting:{other}"))),
    }
}

fn parse_aliyun_biz(data: &Value) -> Result<Value, String> {
    let raw = data
        .get("bizExt")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "阿里云盘登录结果缺少 bizExt".to_string())?;
    let decoded = decode_biz_ext(raw)?;
    let text = String::from_utf8_lossy(&decoded);
    let value: Value = match serde_json::from_str(&text) {
        Ok(value) => value,
        Err(first_err) => {
            // 阿里云偶尔会在昵称等字段里塞入孤立代理项（lone surrogate），
            // serde_json 会拒绝整段 JSON；替换后再试一次。
            let sanitized = sanitize_lone_surrogates(&text);
            match serde_json::from_str(&sanitized) {
                Ok(value) => value,
                Err(_) => extract_aliyun_login_fields(&text)
                    .ok_or_else(|| format!("阿里云盘登录结果不是有效 JSON: {first_err}"))?,
            }
        }
    };
    if let Some(login) = value.pointer("/pds_login_result") {
        return Ok(login.clone());
    }
    if value.get("accessToken").is_some() || value.get("access_token").is_some() {
        return Ok(value);
    }
    Err("阿里云盘登录结果缺少 pds_login_result".to_string())
}

fn decode_biz_ext(raw: &str) -> Result<Vec<u8>, String> {
    for engine in [&STANDARD, &URL_SAFE, &URL_SAFE_NO_PAD] {
        if let Ok(bytes) = engine.decode(raw) {
            return Ok(bytes);
        }
    }
    Err("阿里云盘登录结果解码失败".to_string())
}

/// 把孤立 UTF-16 代理项转成 U+FFFD，保留合法的代理对。
fn sanitize_lone_surrogates(text: &str) -> String {
    let chars: Vec<char> = text.chars().collect();
    let mut out = String::with_capacity(text.len());
    let mut i = 0usize;
    let mut in_string = false;
    while i < chars.len() {
        let ch = chars[i];
        if !in_string {
            out.push(ch);
            if ch == '"' {
                in_string = true;
            }
            i += 1;
            continue;
        }
        if ch == '\\' && i + 1 < chars.len() {
            if chars[i + 1] == 'u' && i + 5 < chars.len() {
                let hex: String = chars[i + 2..i + 6].iter().collect();
                if let Ok(code) = u32::from_str_radix(&hex, 16) {
                    if (0xD800..=0xDBFF).contains(&code) {
                        let has_pair = i + 11 < chars.len()
                            && chars[i + 6] == '\\'
                            && chars[i + 7] == 'u'
                            && u32::from_str_radix(
                                &chars[i + 8..i + 12].iter().collect::<String>(),
                                16,
                            )
                            .map(|low| (0xDC00..=0xDFFF).contains(&low))
                            .unwrap_or(false);
                        if has_pair {
                            out.push_str(&chars[i..i + 12].iter().collect::<String>());
                            i += 12;
                        } else {
                            out.push_str("\\uFFFD");
                            i += 6;
                        }
                        continue;
                    }
                    if (0xDC00..=0xDFFF).contains(&code) {
                        out.push_str("\\uFFFD");
                        i += 6;
                        continue;
                    }
                    out.push_str(&chars[i..i + 6].iter().collect::<String>());
                    i += 6;
                    continue;
                }
                out.push_str("\\uFFFD");
                i += 6;
                continue;
            }
            out.push(ch);
            if i + 1 < chars.len() {
                out.push(chars[i + 1]);
            }
            i += 2;
            continue;
        }
        if ch == '"' {
            in_string = false;
        }
        out.push(ch);
        i += 1;
    }
    out
}

fn extract_aliyun_login_fields(text: &str) -> Option<Value> {
    let access = extract_json_string(text, "accessToken")?;
    let refresh = extract_json_string(text, "refreshToken")?;
    if access.is_empty() || refresh.is_empty() {
        return None;
    }
    Some(json!({
        "accessToken": access,
        "refreshToken": refresh,
        "expiresIn": extract_json_u64(text, "expiresIn"),
        "userId": extract_json_string(text, "userId"),
        "nickName": extract_json_string(text, "nickName"),
        "defaultDriveId": extract_json_string(text, "defaultDriveId"),
    }))
}

fn extract_json_string(text: &str, key: &str) -> Option<String> {
    let needle = format!("\"{key}\"");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let colon = rest.find(':')?;
    let rest = rest[colon + 1..].trim_start();
    let rest = rest.strip_prefix('"')?;
    let mut escaped = false;
    for (index, ch) in rest.char_indices() {
        if escaped {
            escaped = false;
            continue;
        }
        match ch {
            '\\' => escaped = true,
            '"' => return Some(rest[..index].to_string()),
            _ => {}
        }
    }
    None
}

fn extract_json_u64(text: &str, key: &str) -> Option<u64> {
    let needle = format!("\"{key}\"");
    let start = text.find(&needle)? + needle.len();
    let rest = &text[start..];
    let colon = rest.find(':')?;
    let digits: String = rest[colon + 1..]
        .trim_start()
        .chars()
        .take_while(|ch| ch.is_ascii_digit())
        .collect();
    digits.parse().ok()
}

async fn exchange_aliyun(
    state: &ServerState,
    access_token: &str,
    login: &Value,
) -> Result<Value, String> {
    let client = state.storages.http().raw();
    // 1) 用扫码得到的临时 accessToken 换取一次性 code 的跳转地址。
    let resp = client
        .post(ALIYUN_TOKEN_LOGIN)
        .json(&json!({ "token": access_token }))
        .header(reqwest::header::USER_AGENT, user_agent())
        .send()
        .await
        .map_err(|err| format!("阿里云盘确认登录失败: {err}"))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|err| format!("阿里云盘确认登录响应无效: {err}"))?;
    if !status.is_success() {
        return Err(format!("阿里云盘确认登录失败: {payload}"));
    }
    let goto = payload
        .get("goto")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "阿里云盘确认登录响应缺少 goto".to_string())?;
    let goto_url = url::Url::parse(goto).map_err(|err| format!("阿里云盘跳转地址无效: {err}"))?;
    let code = goto_url
        .query_pairs()
        .find(|(key, _)| key == "code")
        .map(|(_, value)| value.to_string())
        .filter(|value| !value.is_empty())
        .ok_or_else(|| "阿里云盘跳转地址缺少 code".to_string())?;

    // 2) 访问一次 goto（与官方 Web 行为一致），再从 code 换正式 token。
    let _ = client
        .get(goto)
        .header(reqwest::header::USER_AGENT, user_agent())
        .send()
        .await;

    let resp = client
        .post(ALIYUN_TOKEN_GET)
        .json(&json!({
            "code": code,
            "loginType": "normal",
            "deviceId": "aliyundrive",
            "client_id": builtin_apps::aliyun_web_client_id(),
        }))
        .header(reqwest::header::USER_AGENT, user_agent())
        .send()
        .await
        .map_err(|err| format!("阿里云盘换取令牌失败: {err}"))?;
    let status = resp.status();
    let token: Value = resp
        .json()
        .await
        .map_err(|err| format!("阿里云盘令牌响应无效: {err}"))?;
    if status.is_success() && token.get("refresh_token").and_then(Value::as_str).is_some() {
        return Ok(json!({
            "access_token": token.get("access_token").cloned().unwrap_or(Value::Null),
            "refresh_token": token.get("refresh_token").cloned().unwrap_or(Value::Null),
            "expires_in": token.get("expires_in").cloned().unwrap_or(Value::Null),
            "user_id": token.get("user_id").cloned().unwrap_or(Value::Null),
            "nick_name": token.get("nick_name").cloned().unwrap_or(Value::Null),
            "default_drive_id": token.get("default_drive_id").cloned().unwrap_or(Value::Null),
        }));
    }

    // 某些账号/风控场景下 token/get 可能失败，但扫码结果本身已经带有正式令牌。
    let fallback_refresh = login
        .get("refreshToken")
        .and_then(Value::as_str)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| format!("阿里云盘令牌交换失败: {token}"))?;
    Ok(json!({
        "access_token": login.get("accessToken").cloned().unwrap_or(Value::Null),
        "refresh_token": fallback_refresh,
        "expires_in": login.get("expiresIn").cloned().unwrap_or(Value::Null),
        "user_id": login.get("userId").cloned().unwrap_or(Value::Null),
        "nick_name": login.get("nickName").cloned().unwrap_or(Value::Null),
        "default_drive_id": login.get("defaultDriveId").cloned().unwrap_or(Value::Null),
    }))
}

async fn poll_baidu(state: &ServerState, flow: &AuthFlow) -> Result<PollOutcome, String> {
    let AuthFlow::BaiduDevice {
        device_code,
        interval,
        expires_at,
        last_poll,
    } = flow
    else {
        return Err("授权会话类型不匹配".into());
    };
    if Instant::now() >= *expires_at {
        return Err("设备码已过期，请重新发起授权".into());
    }
    if last_poll.elapsed() < Duration::from_secs(*interval) {
        return Ok(PollOutcome::Pending("waiting".into()));
    }
    // 先更新轮询时间，避免前端 2 秒轮询时反复打百度接口。
    if let Some(item) = state
        .oauth_pending
        .lock()
        .expect("oauth pending poisoned")
        .values_mut()
        .find(|item| matches!(item.flow, AuthFlow::BaiduDevice { device_code: ref code, .. } if code == device_code))
    {
        if let AuthFlow::BaiduDevice { last_poll, .. } = &mut item.flow {
            *last_poll = Instant::now();
        }
    }

    let resp = state
        .storages
        .http()
        .raw()
        .post(BAIDU_TOKEN)
        .form(&[
            ("grant_type", "device_token"),
            ("code", device_code.as_str()),
            ("client_id", builtin_apps::baidu_device_app_key().as_str()),
            (
                "client_secret",
                builtin_apps::baidu_device_secret_key().as_str(),
            ),
        ])
        .header(reqwest::header::USER_AGENT, user_agent())
        .send()
        .await
        .map_err(|err| format!("百度设备码轮询失败: {err}"))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|err| format!("百度设备码响应无效: {err}"))?;
    if let Some(token) = payload.get("access_token").and_then(Value::as_str) {
        if !token.is_empty() {
            return Ok(PollOutcome::Token(json!({
                "access_token": token,
                "refresh_token": payload.get("refresh_token").cloned().unwrap_or(Value::Null),
                "expires_in": payload.get("expires_in").cloned().unwrap_or(Value::Null),
                "scope": payload.get("scope").cloned().unwrap_or(Value::Null),
            })));
        }
    }
    let error = payload
        .get("error")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let description = payload
        .get("error_description")
        .and_then(Value::as_str)
        .unwrap_or_default();
    match error {
        "authorization_pending" | "slow_down" => Ok(PollOutcome::Pending("waiting".into())),
        "expired_token" => Err("设备码已过期，请重新发起授权".into()),
        "access_denied" => Err("已拒绝授权".into()),
        _ if !status.is_success() => Err(if description.is_empty() {
            format!("百度授权失败: {payload}")
        } else {
            format!("百度授权失败: {description}")
        }),
        _ => Err(format!("百度授权失败: {payload}")),
    }
}

fn credential_patch(provider: &str, token: &Value) -> Value {
    if provider == "aliyundrive_open" {
        json!({
            "auth_mode": "web",
            "refresh_token": token.get("refresh_token").cloned().unwrap_or(Value::Null),
            "access_token": token.get("access_token").cloned().unwrap_or(Value::Null),
            "expires_in": token.get("expires_in").cloned().unwrap_or(Value::Null),
        })
    } else {
        json!({
            "auth_mode": token.get("auth_mode").and_then(Value::as_str).unwrap_or("device"),
            "refresh_token": token.get("refresh_token").cloned().unwrap_or(Value::Null),
            "access_token": token.get("access_token").cloned().unwrap_or(Value::Null),
            "expires_in": token.get("expires_in").cloned().unwrap_or(Value::Null),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn qr_svg_is_generated() {
        let svg = qr_svg("https://example.com/qrcode").unwrap();
        assert!(svg.contains("<svg"));
        assert!(svg.contains("</svg>"));
    }

    #[test]
    fn normalize_provider_accepts_aliases() {
        assert_eq!(normalize_provider("aliyun"), Some("aliyundrive_open"));
        assert_eq!(normalize_provider("baidu"), Some("baidupan"));
        assert_eq!(normalize_provider("115"), Some("pan115"));
        assert_eq!(normalize_provider("115pan"), Some("pan115"));
        assert_eq!(normalize_provider("unknown"), None);
    }

    #[test]
    fn credential_patch_keeps_115_auth_mode() {
        let patch = credential_patch(
            "pan115",
            &json!({"access_token": "a", "refresh_token": "r", "auth_mode": "web"}),
        );
        assert_eq!(patch["auth_mode"], "web");
        assert_eq!(patch["refresh_token"], "r");
    }

    #[test]
    fn credential_patch_uses_web_mode_for_aliyun() {
        let patch = credential_patch(
            "aliyundrive_open",
            &json!({"access_token": "a", "refresh_token": "r"}),
        );
        assert_eq!(patch["auth_mode"], "web");
        assert_eq!(patch["refresh_token"], "r");
    }

    #[test]
    fn parses_aliyun_qr_login_biz_ext() {
        let raw = json!({
            "pds_login_result": {
                "accessToken": "access",
                "refreshToken": "refresh",
                "expiresIn": 7200,
                "userId": "user",
                "defaultDriveId": "drive"
            }
        });
        let encoded = STANDARD.encode(serde_json::to_vec(&raw).unwrap());
        let data = json!({ "bizExt": encoded });
        let parsed = parse_aliyun_biz(&data).expect("biz ext");
        assert_eq!(parsed["accessToken"], "access");
        assert_eq!(parsed["refreshToken"], "refresh");
    }

    #[test]
    fn parses_aliyun_biz_ext_with_lone_surrogate() {
        // 昵称里带孤立代理项时，serde_json 会拒绝整段 JSON；解析器应能清洗后继续。
        let raw = r#"{"pds_login_result":{"accessToken":"access","refreshToken":"refresh","expiresIn":7200,"nickName":"\ud800"}}"#;
        let encoded = STANDARD.encode(raw.as_bytes());
        let data = json!({ "bizExt": encoded });
        let parsed = parse_aliyun_biz(&data).expect("biz ext with lone surrogate");
        assert_eq!(parsed["accessToken"], "access");
        assert_eq!(parsed["refreshToken"], "refresh");
    }

    #[test]
    fn parses_aliyun_biz_ext_with_invalid_utf8_fields() {
        let mut raw = br#"{"pds_login_result":{"accessToken":"access","refreshToken":"refresh","nickName":"X"}}"#.to_vec();
        let pos = raw
            .iter()
            .position(|byte| *byte == b'X')
            .expect("placeholder");
        raw[pos] = 0xFF;
        let encoded = STANDARD.encode(raw);
        let data = json!({ "bizExt": encoded });
        let parsed = parse_aliyun_biz(&data).expect("biz ext");
        assert_eq!(parsed["accessToken"], "access");
        assert_eq!(parsed["refreshToken"], "refresh");
    }

    #[test]
    fn normalizes_web_login_token() {
        let token = normalize_aliyun_login_token(&json!({
            "accessToken": "a",
            "refreshToken": "r",
            "expiresIn": 3600
        }))
        .expect("token");
        assert_eq!(token["access_token"], "a");
        assert_eq!(token["refresh_token"], "r");
        assert_eq!(token["expires_in"], 3600);
    }

    #[test]
    fn normalizes_web_login_token_from_biz_ext() {
        let raw = json!({
            "pds_login_result": {
                "accessToken": "access",
                "refreshToken": "refresh",
                "expiresIn": 7200,
                "userId": "user"
            }
        });
        let encoded = STANDARD.encode(serde_json::to_vec(&raw).unwrap());
        let token =
            normalize_aliyun_login_token(&json!({ "bizExt": encoded })).expect("biz ext token");
        assert_eq!(token["access_token"], "access");
        assert_eq!(token["refresh_token"], "refresh");
        assert_eq!(token["user_id"], "user");
    }
}
