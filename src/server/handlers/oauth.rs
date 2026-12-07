//! 飞牛式网页/扫码授权：用户只看到“授权登录”，不再填写开放平台应用参数。
//!
//! - 阿里云盘：官方网页扫码登录，服务端确认后换到 access/refresh token；
//! - 百度网盘：官方设备码授权，用户打开官方页面输入验证码；
//! - 115 网盘：仍走已有的设备码 + PKCE 扫码流程（见 `storage::pan115_auth`）。
//!
//! 所有临时会话只保存在内存，重启后需要重新授权；授权成功后凭证会
//! 自动写回已有云盘，或返回给前端随新云盘一起保存。

use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use crate::storage::builtin_apps;
use axum::extract::{Query, State};
use axum::Json;
use base64::{engine::general_purpose::STANDARD, Engine as _};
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
const BAIDU_DEVICE_CODE: &str = "https://openapi.baidu.com/oauth/2.0/device/code";
const BAIDU_TOKEN: &str = "https://openapi.baidu.com/oauth/2.0/token";

#[derive(Clone)]
enum AuthFlow {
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
}

#[derive(Clone)]
pub struct PendingAuth {
    provider: String,
    storage_id: Option<String>,
    flow: AuthFlow,
    status: String,
    result: Option<Value>,
    error: Option<String>,
    created_at: Instant,
    polling: bool,
}

pub type OAuthPending = std::sync::Arc<Mutex<HashMap<String, PendingAuth>>>;

#[derive(Debug, Deserialize)]
pub struct StartInput {
    pub provider: String,
    /// 编辑已有云盘时传入，授权成功后直接写入该云盘配置。
    pub storage_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct ResultQuery {
    pub state: String,
}

fn normalize_provider(value: &str) -> Option<&'static str> {
    match value.trim().to_ascii_lowercase().as_str() {
        "aliyundrive_open" | "aliyundrive" | "aliyun" | "ali" => Some("aliyundrive_open"),
        "baidupan" | "baidu" | "baidupan_open" => Some("baidupan"),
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
    let (flow, payload) = if provider == "aliyundrive_open" {
        start_aliyun(&state, &session_id).await?
    } else {
        start_baidu(&state, &session_id).await?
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
            "user_code": user_code,
            "qr_image_url": qr_image_url,
            "expires_in": expires_in,
            "poll_interval": interval,
            "message": "请打开百度授权页面并输入验证码，完成后回到此窗口",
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
            return ok(json!({ "status": item.status.clone() }));
        }
        item.polling = true;
        (
            item.provider.clone(),
            item.flow.clone(),
            item.storage_id.clone(),
            item.status.clone(),
            item.result.clone(),
            item.error.clone(),
        )
    };

    if let Some(error) = snapshot.5 {
        finish_poll(&state, &query.state);
        return ok(json!({ "status": "error", "message": error }));
    }
    if let Some(token) = snapshot.4 {
        finish_poll(&state, &query.state);
        return ok(json!({ "status": "ok", "token": token }));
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

    {
        let mut pending = state.oauth_pending.lock().expect("oauth pending poisoned");
        if let Some(item) = pending.get_mut(&query.state) {
            item.polling = false;
            item.status = next_status.clone();
            item.result = token.clone();
            item.error = error.clone();
        }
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
        ("aliyundrive_open", AuthFlow::AliyunQr { t, ck, .. }) => poll_aliyun(state, *t, ck).await,
        ("baidupan", AuthFlow::BaiduDevice { .. }) => poll_baidu(state, flow).await,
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
    let decoded = STANDARD
        .decode(raw)
        .map_err(|err| format!("阿里云盘登录结果解码失败: {err}"))?;
    let value: Value = serde_json::from_slice(&decoded)
        .map_err(|err| format!("阿里云盘登录结果不是有效 JSON: {err}"))?;
    value
        .pointer("/pds_login_result")
        .cloned()
        .ok_or_else(|| "阿里云盘登录结果缺少 pds_login_result".to_string())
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
            "auth_mode": "device",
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
        assert_eq!(normalize_provider("pan115"), None);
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
}
