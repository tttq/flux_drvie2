//! 阿里云盘 / 百度网盘官方 OAuth 登录中转。
//!
//! 前端只拿到 state，浏览器跳转到网盘自己的授权页；回调在本机完成
//! code → token 交换，前端轮询结果后自动填入 refresh_token/access_token。

use crate::server::middleware::{ok, ApiResult, AuthUser};
use crate::server::ServerState;
use axum::extract::{Query, State};
use axum::http::HeaderMap;
use axum::response::{Html, IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::{json, Value};
use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

#[derive(Clone)]
pub struct PendingOAuth {
    pub provider: String,
    pub client_id: String,
    pub client_secret: String,
    pub redirect_uri: String,
    pub storage_id: Option<String>,
    pub created_at: Instant,
    pub result: Option<Value>,
    pub error: Option<String>,
}

pub type OAuthPending = std::sync::Arc<Mutex<HashMap<String, PendingOAuth>>>;

#[derive(Debug, Deserialize)]
pub struct StartInput {
    pub provider: String,
    pub client_id: String,
    #[serde(default)]
    pub client_secret: String,
    pub redirect_uri: Option<String>,
    /// 编辑已有云盘时传入，回调成功后直接写入该云盘配置。
    pub storage_id: Option<String>,
}

#[derive(Debug, Deserialize)]
pub struct CallbackQuery {
    pub code: Option<String>,
    pub state: Option<String>,
    pub error: Option<String>,
    pub error_description: Option<String>,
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

fn callback_url(headers: &HeaderMap, state: &ServerState, input: &Option<String>) -> String {
    if let Some(value) = input.as_deref().map(str::trim).filter(|v| !v.is_empty()) {
        return value.to_string();
    }
    if let Some(public_url) = state
        .cfg
        .server
        .public_url
        .as_deref()
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        return format!(
            "{}/api/storages/oauth/callback",
            public_url.trim_end_matches('/')
        );
    }
    let host = headers
        .get(axum::http::header::HOST)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("127.0.0.1:19798");
    let scheme = headers
        .get("x-forwarded-proto")
        .and_then(|value| value.to_str().ok())
        .unwrap_or("http");
    format!("{scheme}://{host}/api/storages/oauth/callback")
}

pub async fn start(
    State(state): State<ServerState>,
    _auth: AuthUser,
    headers: HeaderMap,
    Json(input): Json<StartInput>,
) -> ApiResult<Value> {
    let provider = normalize_provider(&input.provider)
        .ok_or_else(|| crate::utils::error::FluxError::Invalid("该网盘不支持网页授权".into()))?;
    let client_id = input.client_id.trim();
    let mut client_id = client_id.to_string();
    let mut client_secret = input.client_secret.trim().to_string();
    let mut storage_id = input.storage_id.clone();
    if let Some(id) = storage_id.as_deref() {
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
        let stored = state.storages.config(id).unwrap_or_else(|| json!({}));
        let read = |keys: &[&str]| {
            keys.iter()
                .filter_map(|key| stored.get(*key).and_then(Value::as_str))
                .map(str::trim)
                .find(|value| !value.is_empty() && *value != "••••••")
                .map(str::to_string)
        };
        if client_id.is_empty() || client_id == "••••••" {
            if let Some(value) = read(&["client_id", "app_key"]) {
                client_id = value;
            }
        }
        if client_secret.is_empty() || client_secret == "••••••" {
            if let Some(value) = read(&["client_secret", "secret_key"]) {
                client_secret = value;
            }
        }
        storage_id = Some(id.to_string());
    }
    if client_id.is_empty() {
        return Err(crate::utils::error::FluxError::Invalid("请先填写 client_id".into()).into());
    }
    if client_secret.is_empty() {
        return Err(crate::utils::error::FluxError::Invalid(
            "网页授权需要填写 client_secret（开放平台应用密钥）".into(),
        )
        .into());
    }
    let redirect_uri = callback_url(&headers, &state, &input.redirect_uri);
    let oauth_state = uuid::Uuid::new_v4().to_string();
    let mut pending = state.oauth_pending.lock().expect("oauth pending poisoned");
    pending.retain(|_, item| item.created_at.elapsed() < Duration::from_secs(15 * 60));
    pending.insert(
        oauth_state.clone(),
        PendingOAuth {
            provider: provider.to_string(),
            client_id: client_id.clone(),
            client_secret: client_secret.clone(),
            redirect_uri: redirect_uri.clone(),
            storage_id,
            created_at: Instant::now(),
            result: None,
            error: None,
        },
    );
    drop(pending);

    let mut url = if provider == "aliyundrive_open" {
        url::Url::parse("https://openapi.alipan.com/oauth/authorize")
    } else {
        url::Url::parse("https://openapi.baidu.com/oauth/2.0/authorize")
    }
    .map_err(|err| crate::utils::error::FluxError::Internal(format!("授权地址无效: {err}")))?;
    {
        let mut query = url.query_pairs_mut();
        query.append_pair("response_type", "code");
        query.append_pair("client_id", &client_id);
        query.append_pair("redirect_uri", &redirect_uri);
        query.append_pair("state", &oauth_state);
        query.append_pair(
            "scope",
            if provider == "aliyundrive_open" {
                "user:base,file:all:read,file:all:write"
            } else {
                "basic,netdisk"
            },
        );
    }
    ok(json!({
        "provider": provider,
        "state": oauth_state,
        "authorize_url": url.to_string(),
        "redirect_uri": redirect_uri,
    }))
}

pub async fn callback(
    State(state): State<ServerState>,
    Query(query): Query<CallbackQuery>,
) -> Response {
    let Some(oauth_state) = query.state.as_deref() else {
        return Html(oauth_page(false, "缺少 state 参数", None)).into_response();
    };
    let pending = state
        .oauth_pending
        .lock()
        .expect("oauth pending poisoned")
        .get_mut(oauth_state)
        .map(|item| item.clone());
    let Some(item) = pending else {
        return Html(oauth_page(false, "授权会话已过期，请重新发起", None)).into_response();
    };
    if let Some(error) = query.error.as_deref() {
        let message = query.error_description.as_deref().unwrap_or(error);
        if let Some(slot) = state
            .oauth_pending
            .lock()
            .expect("oauth pending poisoned")
            .get_mut(oauth_state)
        {
            slot.error = Some(message.to_string());
        }
        return Html(oauth_page(false, message, Some(oauth_state))).into_response();
    }
    let Some(code) = query.code.as_deref().filter(|value| !value.is_empty()) else {
        return Html(oauth_page(false, "授权回调缺少 code", Some(oauth_state))).into_response();
    };

    let result = exchange_token(&state, &item, code).await;
    let result = match result {
        Ok(value) => {
            if let Some(storage_id) = item.storage_id.as_deref() {
                let patch = credential_patch(&item, &value);
                match state
                    .storages
                    .apply_credentials(&state.db, storage_id, patch)
                    .await
                {
                    Ok(_) => Ok(value),
                    Err(err) => Err(format!("授权成功，但保存凭证失败: {err}")),
                }
            } else {
                Ok(value)
            }
        }
        Err(err) => Err(err),
    };
    let mut guard = state.oauth_pending.lock().expect("oauth pending poisoned");
    if let Some(slot) = guard.get_mut(oauth_state) {
        match result {
            Ok(value) => {
                slot.result = Some(value);
                return Html(oauth_page(
                    true,
                    "授权成功，可以关闭此窗口",
                    Some(oauth_state),
                ))
                .into_response();
            }
            Err(err) => {
                slot.error = Some(err.clone());
                return Html(oauth_page(false, &err, Some(oauth_state))).into_response();
            }
        }
    }
    drop(guard);
    Html(oauth_page(false, "授权会话已过期", None)).into_response()
}

/// 将 OAuth 结果映射为适配器实际使用的配置字段。
fn credential_patch(item: &PendingOAuth, token: &Value) -> Value {
    if item.provider == "aliyundrive_open" {
        json!({
            "client_id": item.client_id,
            "client_secret": item.client_secret,
            "refresh_token": token.get("refresh_token").cloned().unwrap_or(Value::Null),
            "access_token": token.get("access_token").cloned().unwrap_or(Value::Null),
        })
    } else {
        json!({
            "app_key": item.client_id,
            "secret_key": item.client_secret,
            "refresh_token": token.get("refresh_token").cloned().unwrap_or(Value::Null),
            "access_token": token.get("access_token").cloned().unwrap_or(Value::Null),
        })
    }
}

async fn exchange_token(
    state: &ServerState,
    item: &PendingOAuth,
    code: &str,
) -> Result<Value, String> {
    let client = state.storages.http().raw();
    if item.provider == "aliyundrive_open" {
        let resp = client
            .post("https://openapi.alipan.com/oauth/access_token")
            .json(&json!({
                "client_id": item.client_id,
                "client_secret": item.client_secret,
                "grant_type": "authorization_code",
                "code": code,
                "redirect_uri": item.redirect_uri,
            }))
            .send()
            .await
            .map_err(|err| format!("阿里云盘换取令牌失败: {err}"))?;
        let status = resp.status();
        let payload: Value = resp
            .json()
            .await
            .map_err(|err| format!("阿里云盘令牌响应无效: {err}"))?;
        if !status.is_success() || payload.get("refresh_token").is_none() {
            return Err(format!("阿里云盘授权失败: {payload}"));
        }
        return Ok(json!({
            "provider": item.provider,
            "access_token": payload.get("access_token").cloned().unwrap_or(Value::Null),
            "refresh_token": payload.get("refresh_token").cloned().unwrap_or(Value::Null),
            "expires_in": payload.get("expires_in").cloned().unwrap_or(Value::Null),
        }));
    }
    let resp = client
        .post("https://openapi.baidu.com/oauth/2.0/token")
        .form(&[
            ("grant_type", "authorization_code"),
            ("code", code),
            ("client_id", item.client_id.as_str()),
            ("client_secret", item.client_secret.as_str()),
            ("redirect_uri", item.redirect_uri.as_str()),
        ])
        .send()
        .await
        .map_err(|err| format!("百度网盘换取令牌失败: {err}"))?;
    let status = resp.status();
    let payload: Value = resp
        .json()
        .await
        .map_err(|err| format!("百度网盘令牌响应无效: {err}"))?;
    if !status.is_success() || payload.get("refresh_token").is_none() {
        return Err(format!("百度网盘授权失败: {payload}"));
    }
    Ok(json!({
        "provider": item.provider,
        "access_token": payload.get("access_token").cloned().unwrap_or(Value::Null),
        "refresh_token": payload.get("refresh_token").cloned().unwrap_or(Value::Null),
        "expires_in": payload.get("expires_in").cloned().unwrap_or(Value::Null),
    }))
}

pub async fn result(
    State(state): State<ServerState>,
    _auth: AuthUser,
    Query(query): Query<ResultQuery>,
) -> ApiResult<Value> {
    let pending = state
        .oauth_pending
        .lock()
        .expect("oauth pending poisoned")
        .get(&query.state)
        .cloned();
    let Some(item) = pending else {
        return Err(
            crate::utils::error::FluxError::NotFound("授权会话不存在或已过期".into()).into(),
        );
    };
    if let Some(error) = item.error {
        return ok(json!({ "status": "error", "message": error }));
    }
    if let Some(value) = item.result {
        return ok(json!({ "status": "ok", "token": value }));
    }
    ok(json!({ "status": "pending" }))
}

fn oauth_page(success: bool, message: &str, state: Option<&str>) -> String {
    let payload = json!({
        "type": "flux-oauth",
        "ok": success,
        "message": message,
        "state": state,
    });
    let payload_json = serde_json::to_string(&payload)
        .unwrap_or_else(|_| "{\"type\":\"flux-oauth\",\"ok\":false}".into())
        .replace('<', "\\u003c")
        .replace('>', "\\u003e")
        .replace('&', "\\u0026");
    let title = if success {
        "授权成功"
    } else {
        "授权未完成"
    };
    format!(
        "<!doctype html><html><head><meta charset=\"utf-8\"><title>FluxDrive 授权</title></head>\
         <body style=\"font-family:system-ui;padding:40px;text-align:center\">\
         <h2>{title}</h2><p id=\"oauthMessage\"></p>\
         <script>const payload={payload_json};\
         document.getElementById('oauthMessage').textContent=payload.message||'';\
         if(window.opener){{window.opener.postMessage(payload, location.origin);}}\
         if(payload.ok){{setTimeout(function(){{window.close();}}, 1200);}}</script>\
         </body></html>"
    )
}

#[cfg(test)]
mod tests {
    use super::oauth_page;

    #[test]
    fn oauth_page_escapes_untrusted_message() {
        let page = oauth_page(false, "</script><img src=x onerror=alert(1)>", Some("s"));
        assert!(!page.contains("</script><img"));
        assert!(page.contains("\\u003c/script\\u003e"));
    }
}
